//! Source states (sm-2eo.4): a skill whose copy is gone from its source
//! repository, and a skill whose repository could not be contacted.
//!
//! `source_gone` comes from upstream 2962ed0 (#655, #608). An update fetched
//! the repository, and a complete, safe walk of the fetched tree found no
//! skill at its path; see `upstream_absence_is_certain` in
//! `commands::skills`. Nothing else proves removal.
//!
//! `source_unreachable` is this fork's. The repository itself did not answer:
//! a network failure, a credential failure, or a "not found" from the host.
//! A host answers "not found" to an account that lacks access, so that answer
//! never proves a skill is gone.
//!
//! Both live in the existing `update_status` column, so no migration. Both
//! persist (the owner's decision of 2026-12-09): checks and automatic rounds
//! leave the skill alone, and only an owner's act ends the state: a manual
//! update that succeeds, or pointing the skill at another source
//! (`skills set-source`). The local copy, its source binding and its baseline
//! are kept.

use serde::Serialize;

use super::audit_log::AuditDraft;
use super::skill_store::{SkillRecord, SkillStore};
use super::skill_update_merge::pending;
use super::watched_upstreams;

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

/// A held merge can never finish against a source that is gone, so its record
/// and its staged versions are removed (owner's decision, detail 3). The
/// library copy, local edits included, and the baseline are left alone.
pub fn drop_held_merge(store: &SkillStore, skill: &SkillRecord) {
    match pending::remove(&skill.id) {
        Ok(false) => {}
        Ok(true) => store.log_audit(
            AuditDraft::new("merge")
                .skill(skill.id.clone(), skill.name.clone())
                .detail("dropped; source gone, local edits kept")
                .ok(),
        ),
        Err(err) => log::warn!(
            "could not remove the held merge of {} after its source was found gone: {err:#}",
            skill.id
        ),
    }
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
/// is gone. A watch on the very location that is gone is not a suggestion.
pub fn switch_suggestions(skill: &SkillRecord) -> Vec<SourceSuggestion> {
    if skill.update_status != SOURCE_GONE {
        return Vec::new();
    }
    let watches = watched_upstreams::list(&skill.id).unwrap_or_else(|err| {
        log::warn!("could not read the watched upstreams of {}: {err}", skill.id);
        Vec::new()
    });
    let current_url = skill
        .source_ref_resolved
        .as_deref()
        .or(skill.source_ref.as_deref());
    watches
        .into_iter()
        .filter(|watch| {
            Some(watch.git_url.as_str()) != current_url
                || watch.subpath.as_deref() != skill.source_subpath.as_deref()
        })
        .map(|watch| SourceSuggestion {
            git_url: watch.git_url,
            subpath: watch.subpath,
            branch: watch.branch,
        })
        .collect()
}

#[cfg(test)]
mod tests;
