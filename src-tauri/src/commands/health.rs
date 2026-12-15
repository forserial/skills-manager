//! The Health panel's commands (sm-2eo.7). Fork-only.
//!
//! The panel renders the same report as `skills-manager-cli health`. Its
//! actions use the existing commands (`update_skill`, `keep_skill_as_local`,
//! `pin_skill`), except pointing a skill at another Git source, which only the
//! CLI's `skills set-source` offered so far.
//!
//! Addresses reach the panel without credentials or queries. A suggested
//! source is therefore chosen by its watch id, so the address kept with the
//! watch is the one used, and what the action answers is scrubbed too.
use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::commands::skills::{set_git_source_internal, SetSourceResult};
use crate::core::error::AppError;
use crate::core::git_fetcher::addresses_shown;
use crate::core::health_report::{self, HealthReport};
use crate::core::skill_store::SkillStore;
use crate::core::watched_upstreams::{self, WatchedUpstream};

/// The report from what is on record. No network.
#[tauri::command]
pub async fn get_health_report(
    store: State<'_, Arc<SkillStore>>,
) -> Result<HealthReport, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || health_report::build(&store)).await?
}

/// Check the skill sources and the backup remote, then report.
#[tauri::command]
pub async fn check_health(store: State<'_, Arc<SkillStore>>) -> Result<HealthReport, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || health_report::check_and_build(&store)).await?
}

/// Point a skill at another Git source, in place, as `skills set-source`
/// does: at the watched upstream `watch_id` when given, else at `git_url`
/// with `subpath` and `branch` as given. `subpath_given` and `branch_given`
/// say which of the two the owner edited, and `location_confirmed` that they
/// confirmed a watch's own as shown (see [`RepointRequest`]). Without `replace_library_copy` it refuses when the
/// new source's files differ from the library copy, so nothing that may
/// exist nowhere else is replaced unasked.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn set_skill_git_source(
    skill_id: String,
    git_url: String,
    watch_id: Option<String>,
    origin_watch_id: Option<String>,
    subpath: Option<String>,
    branch: Option<String>,
    subpath_given: bool,
    branch_given: bool,
    location_confirmed: bool,
    replace_library_copy: bool,
    store: State<'_, Arc<SkillStore>>,
) -> Result<RepointResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        repoint(
            &store,
            &skill_id,
            RepointRequest {
                git_url: &git_url,
                watch_id: watch_id.as_deref(),
                origin_watch_id: origin_watch_id.as_deref(),
                subpath: subpath.as_deref(),
                branch: branch.as_deref(),
                subpath_given,
                branch_given,
                location_confirmed,
            },
            replace_library_copy,
        )
    })
    .await?
}

/// What pointing a skill at another source did, its address scrubbed.
#[derive(Debug, Clone, Serialize)]
pub struct RepointResult {
    pub skill_id: String,
    pub name: String,
    pub clone_url: String,
    pub subpath: Option<String>,
    pub branch: Option<String>,
    pub revision: String,
    pub content_changed: bool,
}

impl From<SetSourceResult> for RepointResult {
    fn from(result: SetSourceResult) -> Self {
        Self {
            skill_id: result.skill_id,
            name: result.name,
            clone_url: addresses_shown(&result.clone_url),
            subpath: result.subpath,
            branch: result.branch,
            revision: result.revision,
            content_changed: result.content_changed,
        }
    }
}

/// Point `skill_id` where `request` says.
pub(crate) fn repoint(
    store: &SkillStore,
    skill_id: &str,
    request: RepointRequest,
    replace_library_copy: bool,
) -> Result<RepointResult, AppError> {
    let target = repoint_target(skill_id, request)?;
    let proxy_url = store.proxy_url();
    let repointed = set_git_source_internal(
        store,
        skill_id,
        target.git_url.trim(),
        given(target.subpath.as_deref()),
        given(target.branch.as_deref()),
        proxy_url.as_deref(),
        replace_library_copy,
        false,
    );
    repointed.map(RepointResult::from).map_err(|mut err| {
        err.message = addresses_shown(&err.message);
        err
    })
}

/// `value` trimmed, unless nothing is left of it.
fn given(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Refuse a folder or branch sent under an address of the owner's own that
/// is a suggestion's as shown, where the suggestion's may have lost part of
/// its name, unless the owner edited or confirmed it: an address typed over
/// a suggestion leaves its folder and branch as unsure as they were. Whose
/// they are is the suggestion's the form was filled from, when it says
/// (`origin_watch_id`); else any watch of the skill that shows the same, an
/// empty one included, unless one that shows it whole does too. A
/// suggestion named that the skill does not watch is refused, confirmed or
/// not.
fn refuse_a_location_unconfirmed(
    skill_id: &str,
    watches: &[WatchedUpstream],
    request: RepointRequest,
) -> Result<(), AppError> {
    let origin = match request.origin_watch_id {
        Some(origin_id) => Some(origin_of(skill_id, watches, origin_id)?),
        None => None,
    };
    if request.location_confirmed {
        return Ok(());
    }
    let (subpath_unsure, branch_unsure) = match origin {
        Some(origin) => {
            let location = health_report::watch_location(origin);
            (location.subpath_unverified, location.branch_unverified)
        }
        None => {
            let locations: Vec<_> = watches.iter().map(health_report::watch_location).collect();
            let subpath = shown_only_unsure(&locations, request.subpath, |location| {
                (location.subpath.as_deref(), location.subpath_unverified)
            });
            let branch = shown_only_unsure(&locations, request.branch, |location| {
                (location.branch.as_deref(), location.branch_unverified)
            });
            (subpath, branch)
        }
    };
    let unconfirmed =
        (subpath_unsure && !request.subpath_given) || (branch_unsure && !request.branch_given);
    match unconfirmed {
        true => Err(AppError::invalid_input(UNCONFIRMED_LOCATION)),
        false => Ok(()),
    }
}

/// Whether `sent` is a part of a watch's location as some show it unsure
/// and none shows it whole: `part` gives a location's part, and whether it
/// is unsure.
fn shown_only_unsure(
    locations: &[health_report::WatchLocation],
    sent: Option<&str>,
    part: impl Fn(&health_report::WatchLocation) -> (Option<&str>, bool),
) -> bool {
    let sent = given(sent);
    let unsure: Vec<bool> = locations
        .iter()
        .map(part)
        .filter(|(kept, _)| health_report::location_shown(*kept).as_deref() == sent)
        .map(|(_, unsure)| unsure)
        .collect();
    unsure.contains(&true) && !unsure.contains(&false)
}

/// The watch `watch_id` of `skill_id`'s `watches`.
fn watch_of<'a>(
    skill_id: &str,
    watches: &'a [WatchedUpstream],
    watch_id: &str,
) -> Result<&'a WatchedUpstream, AppError> {
    watches.iter().find(|watch| watch.id == watch_id).ok_or_else(|| {
        AppError::not_found(format!(
            "Skill {skill_id} watches no upstream {watch_id}; reload the Health page"
        ))
    })
}

/// The suggestion `origin_id` the form was filled from, among `skill_id`'s
/// `watches`.
fn origin_of<'a>(
    skill_id: &str,
    watches: &'a [WatchedUpstream],
    origin_id: &str,
) -> Result<&'a WatchedUpstream, AppError> {
    watch_of(skill_id, watches, origin_id).map_err(|_| {
        AppError::invalid_input(format!(
            "The suggestion the form was filled from, {origin_id}, is not one skill \
             {skill_id} watches; reload the Health page"
        ))
    })
}

/// Where a repoint points a skill: an address, with the folder and branch
/// that go with it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RepointTarget {
    pub git_url: String,
    pub subpath: Option<String>,
    pub branch: Option<String>,
}

/// What the owner asked a skill to be pointed at.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RepointRequest<'a> {
    /// The address as given, which a watch named stands in for.
    pub git_url: &'a str,
    /// The watched upstream chosen, if any.
    pub watch_id: Option<&'a str>,
    /// The watched upstream whose suggestion the folder and branch were
    /// filled from, kept when another address replaces its own.
    pub origin_watch_id: Option<&'a str>,
    pub subpath: Option<&'a str>,
    pub branch: Option<&'a str>,
    /// Whether `subpath`, and `branch`, are the owner's own edit: with a
    /// watch named, each replaces the watch's own. Without one, a folder or
    /// branch that is not the owner's own edit may be a suggestion's, kept
    /// as shown under another address.
    pub subpath_given: bool,
    pub branch_given: bool,
    /// Whether the owner confirmed a watch's folder and branch as shown,
    /// where an older version may have kept more with them.
    pub location_confirmed: bool,
}

/// Why a repoint to a watch's folder or branch as shown is refused.
const UNCONFIRMED_LOCATION: &str = "An older version may have kept more with this watched \
     upstream's folder or branch than is shown: confirm them, or correct them, and try again";

/// Where to point `skill_id`: at its watched upstream, at the address kept
/// with the watch whatever came with it, and at the watch's folder and
/// branch except each one the owner edited; or as given when no watch is
/// named. The panel shows the watch's address cut down, so only its id says
/// which one was chosen, and an address sent with it must be that one as
/// shown. An older watch's folder or branch that may have lost part of its
/// name is never used unless the owner confirmed it as shown, whatever else
/// they edited, under the watch's address or another (sm-2eo.7). The
/// suggestion the form was filled from, when one is named, must be one the
/// skill watches either way.
pub(crate) fn repoint_target(
    skill_id: &str,
    request: RepointRequest,
) -> Result<RepointTarget, AppError> {
    let watches = watched_upstreams::list(skill_id)?;
    let Some(watch_id) = request.watch_id else {
        refuse_a_location_unconfirmed(skill_id, &watches, request)?;
        return Ok(RepointTarget {
            git_url: request.git_url.to_string(),
            subpath: request.subpath.map(str::to_string),
            branch: request.branch.map(str::to_string),
        });
    };
    let watch = watch_of(skill_id, &watches, watch_id)?;
    // A suggestion named as the origin is checked here too, an empty name
    // included, as a typed address's is (sm-2eo.7 R9, R10-15).
    if let Some(origin_id) = request.origin_watch_id {
        origin_of(skill_id, &watches, origin_id)?;
    }
    let sent = request.git_url.trim();
    if !sent.is_empty() && sent != addresses_shown(&watch.git_url).trim() {
        return Err(AppError::invalid_input(
            "The address sent is not the chosen watched upstream's: reload the Health page \
             and choose again",
        ));
    }
    let location = health_report::watch_location(watch);
    let unconfirmed =
        |unverified: bool, edited: bool| unverified && !edited && !request.location_confirmed;
    if unconfirmed(location.subpath_unverified, request.subpath_given)
        || unconfirmed(location.branch_unverified, request.branch_given)
    {
        return Err(AppError::invalid_input(UNCONFIRMED_LOCATION));
    }
    let chosen = |edited: bool, given: Option<&str>, kept: Option<String>| {
        if edited {
            given.map(str::to_string)
        } else {
            kept
        }
    };
    Ok(RepointTarget {
        git_url: watch.git_url.clone(),
        subpath: chosen(request.subpath_given, request.subpath, location.subpath),
        branch: chosen(request.branch_given, request.branch, location.branch),
    })
}
