//! Source states (sm-2eo.4): a skill whose copy is gone from its source
//! repository, and a skill whose repository could not be contacted.
//!
//! `source_gone` comes from upstream 2962ed0 (#655, #608). An update fetched
//! the repository, and a complete inspection of the fetched tree proved that
//! no lookup could find the skill; see [`absence`]. Nothing else proves
//! removal.
//!
//! `source_unreachable` is this fork's. The repository itself did not answer:
//! a network failure, a credential failure, or a "not found" from the host.
//! A host answers "not found" to an account that lacks access, so that answer
//! never proves a skill is gone.
//!
//! Both live in the existing `update_status` column, so no migration. Both
//! persist (the owner's decision of 2026-12-09): checks and automatic rounds
//! leave the skill alone, and only an owner's act ends the state: a manual
//! update that succeeds, pointing the skill at another source
//! (`skills set-source`), or keeping the library copy as a local skill
//! (`skills set-source --local`). Until then the local copy, its source
//! binding and its baseline are kept.

use serde::Serialize;

use super::audit_log::AuditDraft;
use super::error::AppError;
use super::skill_store::{SkillRecord, SkillStore};
use super::skill_update_merge::pending;
use super::{git_fetcher, watched_upstreams};

pub(crate) mod absence;
pub(crate) mod set_aside;

pub const SOURCE_GONE: &str = "source_gone";
pub const SOURCE_UNREACHABLE: &str = "source_unreachable";

/// Whether `update_status` is a source state that only an owner's act ends.
pub fn is_source_state(update_status: &str) -> bool {
    matches!(update_status, SOURCE_GONE | SOURCE_UNREACHABLE)
}

/// Whether automatic update rounds pass over `skill` without contacting its
/// source. The backoff schedule for unreachable repositories (sm-2eo.3) is
/// meant to be decided here as well.
pub fn skipped_by_rounds(skill: &SkillRecord) -> bool {
    is_source_state(&skill.update_status)
}

/// Whether `skill` is a local skill with no source folder to read again, as
/// keeping a skill as local leaves it: there is nothing to check or refresh,
/// so checks and updates pass it over rather than fail it.
pub fn has_no_source(skill: &SkillRecord) -> bool {
    skill.source_type == "local" && skill.source_ref.as_deref().map(str::trim).unwrap_or("").is_empty()
}

/// The status to record when an `ls-remote` or a clone failed with `message`.
pub fn status_for_contact_failure(message: &str) -> &'static str {
    if is_unreachable(message) {
        SOURCE_UNREACHABLE
    } else {
        "error"
    }
}

/// Phrases git, curl and libgit2 (including its WinHTTP transport) use when
/// a repository did not answer, refused the credential, or hid itself.
const UNREACHABLE_MARKERS: &[&str] = &[
    // Network and transport.
    "could not resolve host",
    "failed to resolve address",
    "name or service not known",
    "temporary failure in name resolution",
    "no such host",
    "connection refused",
    "actively refused",
    "failed to connect",
    "couldn't connect",
    "could not connect",
    "connection timed out",
    "operation timed out",
    // `git_fetcher`'s own limit on a network clone. Its local cache copy
    // ("Local clone from cache timed out") is a disk matter, not this.
    "git clone timed out",
    "network is unreachable",
    "connection reset",
    "connection was reset",
    "failed to send request",
    "the remote end hung up unexpectedly",
    "unable to access",
    "ssl certificate",
    "certificate verify failed",
    // Credentials.
    "authentication failed",
    "authentication required",
    "too many redirects or authentication replays",
    "could not read username",
    "could not read password",
    "invalid username or password",
    "terminal prompts disabled",
    "permission denied (publickey",
    "could not read from remote repository",
    // Answers that do not say whether the repository exists.
    "does not appear to be a git repository",
    "status code: 401",
    "status code: 403",
    "status code: 404",
    "returned error: 401",
    "returned error: 403",
    "returned error: 404",
];

/// Whether a failed `ls-remote` or clone means the repository could not be
/// contacted, rather than that it answered and the request itself failed (a
/// missing branch, an unsupported URL, a local disk error).
///
/// Apply it only to errors from contacting a repository: a local error can
/// share a phrase with a transport one.
pub fn is_unreachable(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    UNREACHABLE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || (lower.contains("repository") && lower.contains("not found"))
}

/// Drop the held merge of a skill whose source is gone as part of `record`,
/// the write that records it: the merge can never finish against that source
/// (owner's decision, detail 3). The library copy, local edits included, and
/// the baseline stay. The merge is set aside first and put back if `record`
/// fails, so the update stays retryable with the person's choices intact.
/// Call with the repo lock held. A record that names another skill, or cannot
/// be read, is refused and kept.
pub(crate) fn drop_held_merge_unlocked(
    store: &SkillStore,
    skill: &SkillRecord,
    record: impl FnOnce() -> Result<(), AppError>,
) -> Result<(), AppError> {
    let held = pending::load(&skill.id).map_err(AppError::io)?.is_some();
    let mut aside = set_aside::SetAside::default();
    aside
        .directory(&pending::dir_for(&skill.id).map_err(AppError::io)?)
        .map_err(AppError::io)?;
    record()?;
    let dropped = held && !aside.is_empty();
    aside.discard();
    if dropped {
        store.log_audit(
            AuditDraft::new("merge")
                .skill(skill.id.clone(), skill.name.clone())
                .detail("dropped; source gone, local edits kept")
                .ok(),
        );
    }
    Ok(())
}

/// `source`, a Git URL or source reference, as safe to show and to log: no
/// credentials before the host, no query and no fragment.
pub fn redacted_source(source: &str) -> String {
    let source = source.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = source.split_once("://") else {
        return source.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{path}")
}

/// A watched upstream that a skill whose source is gone could switch to
/// with `skills set-source` (owner's decision, detail 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceSuggestion {
    pub git_url: String,
    pub subpath: Option<String>,
    pub branch: Option<String>,
}

/// The watched upstreams `skill` could switch its source to, when its source
/// is gone. A watch on the very location that is gone is not a suggestion,
/// however its URL and path are spelled, and neither is a watch that
/// `set-source` would refuse (a local path or `file://` URL).
pub fn switch_suggestions(skill: &SkillRecord) -> Vec<SourceSuggestion> {
    if skill.update_status != SOURCE_GONE {
        return Vec::new();
    }
    let watches = watched_upstreams::list(&skill.id).unwrap_or_else(|err| {
        log::warn!("could not read the watched upstreams of {}: {err}", skill.id);
        Vec::new()
    });
    let gone_urls: Vec<String> = [skill.source_ref_resolved.as_deref(), skill.source_ref.as_deref()]
        .into_iter()
        .flatten()
        .map(normalized_url)
        .collect();
    let gone_subpath = normalized_subpath(skill.source_subpath.as_deref());
    let gone_branch = normalized_branch(skill.source_branch.as_deref());
    watches
        .into_iter()
        .filter(|watch| git_fetcher::validate_git_url(&watch.git_url).is_ok())
        .filter(|watch| {
            let is_gone_location = gone_urls.contains(&normalized_url(&watch.git_url))
                && normalized_subpath(watch.subpath.as_deref()) == gone_subpath
                && normalized_branch(watch.branch.as_deref()) == gone_branch;
            !is_gone_location
        })
        .map(|watch| SourceSuggestion {
            git_url: watch.git_url,
            subpath: watch.subpath,
            branch: watch.branch,
        })
        .collect()
}

/// A Git URL as compared for sameness: `…/repo`, `…/repo/` and `…/repo.git`
/// name one repository.
fn normalized_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url).trim_end_matches('/').to_string()
}

/// A subpath as compared for sameness: Windows installs store `\`, and the
/// repository root may be spelled as no path or an empty one.
fn normalized_subpath(subpath: Option<&str>) -> Option<String> {
    let subpath = subpath?.replace('\\', "/");
    let subpath = subpath.trim_matches('/');
    (!subpath.is_empty()).then(|| subpath.to_string())
}

fn normalized_branch(branch: Option<&str>) -> Option<&str> {
    branch.map(str::trim).filter(|branch| !branch.is_empty())
}

#[cfg(test)]
mod tests;
