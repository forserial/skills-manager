//! Canonical Pack identity, true Dormancy, and Pack Summary engine (`B-9` / `F18` / `F19`).
//!
//! Promotes the frontend's source normalization rules (`src/lib/skillSource.ts`)
//! into one shared Rust source of truth so CLI and GUI always agree on:
//!
//! - Which pack a skill belongs to (`repo:<host>/<owner>/<repo>`, `site:<domain>`,
//!   `path:<dir>`, `local:import`, `local:folder`, or `unknown`).
//! - Whether a skill is actively deployed (`is_effectively_enabled() && status == "ok"`
//!   across all 5 `TargetKind`s, matching `src/lib/skillDeployments.ts`).
//! - Whether a skill is truly dormant (`!is_deployed && !is_in_any_preset`),
//!   separating preset-assigned undeployed skills from unreferenced dormant ones.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use super::curation_notes::{self, CurationNoteScope};
use super::skill_store::{SkillRecord, SkillStore};
use super::target_registry::SkillDeploymentProjection;
use super::usage_signals;
use super::watched_upstreams;

/// Classification of a skill's canonical pack source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackKind {
    Repo,
    Site,
    LocalImport,
    LocalFolder,
    Unknown,
}

impl PackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Site => "site",
            Self::LocalImport => "local_import",
            Self::LocalFolder => "local_folder",
            Self::Unknown => "unknown",
        }
    }
}

/// Canonical normalized pack identity for one managed skill.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PackIdentity {
    pub pack_key: String,
    pub pack_label: String,
    pub pack_kind: PackKind,
    pub host: Option<String>,
    pub owner_repo: Option<String>,
}

/// Aggregated curation summary for one canonical pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackSummaryDto {
    pub pack_key: String,
    pub pack_label: String,
    pub pack_kind: PackKind,
    pub total_count: usize,
    pub deployed_count: usize,
    pub undeployed_count: usize,
    pub in_preset_count: usize,
    pub dormant_count: usize,
    pub error_count: usize,
    pub evaluated_count: usize,
    pub watched_moved_count: usize,
    pub hermes_used_count: usize,
    pub curation_note: Option<String>,
    pub skill_ids: Vec<String>,
}

fn strip_slashes(value: &str) -> &str {
    value.trim_matches('/')
}

fn strip_query_and_fragment(value: &str) -> &str {
    let trimmed = value.trim();
    match trimmed.find(['?', '#']) {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    }
}

fn strip_git_subpath(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // Collapse GitHub/GitLab/Bitbucket tree/blob subpath URLs back to their repository root:
    // - `owner/repo/tree/<branch>/...` or `owner/repo/blob/<branch>/...` -> `owner/repo`
    // - `group/.../repo/-/tree/<branch>/...` -> `group/.../repo`
    if let Some(dash_idx) = parts.iter().position(|&seg| seg == "-") {
        if dash_idx >= 2
            && parts
                .get(dash_idx + 1)
                .is_some_and(|next| *next == "tree" || *next == "blob")
        {
            return parts[..dash_idx].join("/");
        }
    }
    if parts.len() >= 4 && (parts[2] == "tree" || parts[2] == "blob") {
        return format!("{}/{}", parts[0], parts[1]);
    }
    parts.join("/")
}

fn is_valid_host_token(token: &str) -> bool {
    !token.is_empty()
        && !token.chars().any(char::is_whitespace)
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn is_valid_shorthand_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Normalize any Git reference (HTTPS, SSH, `git@host:owner/repo(.git)`,
/// `host.tld:owner/repo`, `owner/repo`, or GitHub/GitLab subpath URL) into one
/// canonical `PackIdentity`.
fn parse_git_ref(raw: &str) -> Option<PackIdentity> {
    let trimmed = strip_query_and_fragment(raw);
    if trimmed.is_empty() {
        return None;
    }

    let (host, raw_path) = if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("ssh://"))
        .or_else(|| trimmed.strip_prefix("git://"))
    {
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = host_port.split_once(':').map_or(host_port, |(h, _)| h);
        if !is_valid_host_token(host) {
            return None;
        }
        (host, path)
    } else if let Some((user_host, path)) = trimmed.split_once(':') {
        if let Some((user, host)) = user_host.split_once('@') {
            if user.is_empty()
                || user.contains(['/', ' ', '\t'])
                || !is_valid_host_token(host)
            {
                return None;
            }
            (host, path)
        } else if user_host.contains('.') && is_valid_host_token(user_host) {
            // Require a dot in the host so Windows drive paths (`C:/x`) never match.
            (user_host, path)
        } else {
            return None;
        }
    } else {
        // Shorthand `owner/repo(.git)?`
        let (owner, repo) = trimmed.split_once('/')?;
        if repo.contains('/')
            || !is_valid_shorthand_segment(owner)
            || !is_valid_shorthand_segment(repo)
        {
            return None;
        }
        ("github.com", trimmed)
    };

    let mut path = strip_git_subpath(strip_slashes(raw_path));
    // Match shipped Wave 1 (`ef0c07e1`) and frontend `src/lib/skillSource.ts:66`:
    // strip a trailing `.git` suffix case-insensitively at most once, then trim
    // slashes so `.../tools.git` (`repo:github.com/team/tools`),
    // `.../tools.git.git` (`repo:github.com/team/tools.git`), and
    // `https://git.example.org/team/tools/.git` (`repo:git.example.org/team/tools`)
    // preserve exact shipped Wave 1 pack identities while bare `/.git` trims to
    // empty and falls back to `unknown`.
    if path.to_ascii_lowercase().ends_with(".git") {
        path.truncate(path.len() - 4);
    }
    let path = strip_slashes(&path).to_ascii_lowercase();
    if path.is_empty() {
        return None;
    }

    let host = host.to_ascii_lowercase();
    let pack_key = format!("repo:{host}/{path}");
    if !is_canonical_pack_key(&pack_key) {
        return None;
    }
    let pack_label = if host == "github.com" {
        path.clone()
    } else {
        format!("{host}/{path}")
    };

    Some(PackIdentity {
        pack_key,
        pack_label,
        pack_kind: PackKind::Repo,
        host: Some(host),
        owner_repo: Some(path),
    })
}

/// Normalize a `well-known` or non-git HTTP(S) URL into `site:<domain>`.
fn parse_site_ref(raw: &str) -> Option<PackIdentity> {
    let trimmed = strip_query_and_fragment(raw);
    if trimmed.is_empty() {
        return None;
    }

    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if let Some(site_idx) = segments.iter().position(|&s| s == "site") {
        if let Some(domain) = segments.get(site_idx + 1) {
            let domain = domain.to_ascii_lowercase();
            let pack_key = format!("site:{domain}");
            if is_canonical_pack_key(&pack_key) {
                return Some(PackIdentity {
                    pack_key,
                    pack_label: domain.clone(),
                    pack_kind: PackKind::Site,
                    host: Some(domain),
                    owner_repo: None,
                });
            }
        }
    }

    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if host.is_empty() {
        return None;
    }
    // `url::Url` implements the WHATWG URL standard matching JS `new URL(trimmed).host`:
    // default ports (80/443, including leading-zero forms like `:0443`) are omitted,
    // non-default ports are normalized numerically (`:08443` -> `:8443`, `:0` -> `:0`),
    // and IPv6 literals keep bracketed canonical form (`[::1]`, `[2001:db8::1]:8443`)
    // (`CODEX-W10-W1-12`).
    let host_with_port = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let pack_key = format!("site:{host_with_port}");
    if !is_canonical_pack_key(&pack_key) {
        return None;
    }
    Some(PackIdentity {
        pack_key,
        pack_label: host_with_port.clone(),
        pack_kind: PackKind::Site,
        host: Some(host_with_port),
        owner_repo: None,
    })
}

fn is_detached(skill: &SkillRecord) -> bool {
    skill
        .source_ref
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty() && r.trim() == skill.central_path.trim())
}

fn parse_local_path_ref(raw: &str, pack_kind: PackKind) -> Option<PackIdentity> {
    let normalized = raw.trim().replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let pack_key = format!("path:{trimmed}");
    if !is_canonical_pack_key(&pack_key) {
        return None;
    }
    let label = trimmed
        .split('/')
        .filter(|s| !s.is_empty())
        .next_back()
        .unwrap_or(trimmed)
        .to_string();
    Some(PackIdentity {
        pack_key,
        pack_label: label,
        pack_kind,
        host: None,
        owner_repo: None,
    })
}

/// Return `true` iff `key` matches a canonical pack key syntax emitted by
/// [`derive_skill_pack`]:
/// - `"unknown"`, `"local:import"`, `"local:folder"`
/// - `"repo:<lowercase-host>/<lowercase-owner>/<lowercase-repo...>"`
/// - `"site:<canonical-host[:port]>"` (validated via WHATWG `url::Url`)
/// - `"path:<normalized-non-empty-path>"`
///
/// Rejects raw URLs (`https://...`), bare `owner/repo` / `host/owner/repo`,
/// and mistyped human labels (`"Acem Tools"`).
pub fn is_canonical_pack_key(key: &str) -> bool {
    if key.is_empty() || key.trim() != key || key.chars().any(char::is_control) {
        return false;
    }
    if matches!(key, "unknown" | "local:import" | "local:folder") {
        return true;
    }
    if let Some(rest) = key.strip_prefix("repo:") {
        let Some((host, path)) = rest.split_once('/') else {
            return false;
        };
        if !is_valid_host_token(host) || host != host.to_ascii_lowercase() {
            return false;
        }
        if path.is_empty()
            || path != path.to_ascii_lowercase()
            || path.starts_with('/')
            || path.ends_with('/')
            || path.contains("://")
            || path.contains(['?', '#', '\\'])
            || path.chars().any(char::is_whitespace)
        {
            return false;
        }
        let segments: Vec<&str> = path.split('/').collect();
        return !segments.is_empty()
            && segments
                .iter()
                .all(|seg| !seg.is_empty() && *seg != "." && *seg != "..");
    }
    if let Some(rest) = key.strip_prefix("site:") {
        if rest.is_empty()
            || rest.contains("://")
            || rest.contains('/')
            || rest.contains(['?', '#', '@', '\\'])
            || rest.chars().any(char::is_whitespace)
        {
            return false;
        }
        // Split optional trailing `:<port>` without stripping `:80` or `:443`,
        // because `parse_site_ref` preserves non-default ports for either scheme
        // (`http://example.org:443` -> `site:example.org:443`,
        // `https://example.org:80` -> `site:example.org:80`) (`CODEX-W10-W2-11`).
        let (host_part, port_part) = if let Some(bracket_end) = rest.find(']') {
            if !rest.starts_with('[') {
                return false;
            }
            let after = &rest[bracket_end + 1..];
            if after.is_empty() {
                (rest, None)
            } else if let Some(port_str) = after.strip_prefix(':') {
                (&rest[..=bracket_end], Some(port_str))
            } else {
                return false;
            }
        } else if let Some((h, p)) = rest.rsplit_once(':') {
            (h, Some(p))
        } else {
            (rest, None)
        };
        if let Some(port_str) = port_part {
            let Ok(port) = port_str.parse::<u16>() else {
                return false;
            };
            // Accept canonical `0..=65535` (including `0`, matching `url::Url::port()`
            // for `http://example.org:0/skill`) while rejecting zero-padded forms
            // like `:00` or `:0443` (`CODEX-W10-W2-11`).
            if port.to_string() != port_str {
                return false;
            }
        }
        let Ok(parsed) = url::Url::parse(&format!("http://{host_part}")) else {
            return false;
        };
        if parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.port().is_some()
        {
            return false;
        }
        return parsed.host_str() == Some(host_part);
    }
    if let Some(rest) = key.strip_prefix("path:") {
        return !rest.is_empty()
            && rest.trim() == rest
            && !rest.contains("://")
            && !rest.contains('\\')
            && !rest.ends_with('/');
    }
    false
}

/// Derive the canonical pack identity for a managed skill.
///
/// Invariant: every returned `PackIdentity.pack_key` satisfies
/// [`is_canonical_pack_key`].
pub fn derive_skill_pack(skill: &SkillRecord) -> PackIdentity {
    let id = derive_skill_pack_inner(skill);
    debug_assert!(
        is_canonical_pack_key(&id.pack_key),
        "derive_skill_pack emitted non-canonical pack_key: {:?}",
        id.pack_key
    );
    id
}

fn derive_skill_pack_inner(skill: &SkillRecord) -> PackIdentity {
    let raw_ref = skill.source_ref.as_deref().map(str::trim).unwrap_or("");
    let resolved = skill
        .source_ref_resolved
        .as_deref()
        .map(str::trim)
        .unwrap_or("");

    match skill.source_type.as_str() {
        "git" => {
            if let Some(id) = parse_git_ref(resolved).or_else(|| parse_git_ref(raw_ref)) {
                return id;
            }
        }
        "skillssh" => {
            // `source_ref` is `owner/repo/<skill>`, so `source_ref_resolved` wins;
            // fall back to stripping the trailing skill segment from `source_ref`.
            if let Some(id) = parse_git_ref(resolved).or_else(|| parse_git_ref(raw_ref)) {
                return id;
            }
            let parts: Vec<&str> = raw_ref.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() >= 3 {
                let candidate = parts[..parts.len() - 1].join("/");
                if let Some(id) = parse_git_ref(&candidate) {
                    return id;
                }
            }
        }
        "well-known" => {
            if let Some(id) = parse_site_ref(raw_ref).or_else(|| parse_site_ref(resolved)) {
                return id;
            }
        }
        "import" => {
            if !is_detached(skill) {
                if let Some(id) = parse_local_path_ref(raw_ref, PackKind::LocalImport) {
                    return id;
                }
            }
            return PackIdentity {
                pack_key: "local:import".to_string(),
                pack_label: "Imported".to_string(),
                pack_kind: PackKind::LocalImport,
                host: None,
                owner_repo: None,
            };
        }
        "local" => {
            if !is_detached(skill) {
                if let Some(id) = parse_local_path_ref(raw_ref, PackKind::LocalFolder) {
                    return id;
                }
            }
            return PackIdentity {
                pack_key: "local:folder".to_string(),
                pack_label: "Local".to_string(),
                pack_kind: PackKind::LocalFolder,
                host: None,
                owner_repo: None,
            };
        }
        _ => {}
    }

    PackIdentity {
        pack_key: "unknown".to_string(),
        pack_label: "Unknown".to_string(),
        pack_kind: PackKind::Unknown,
        host: None,
        owner_repo: None,
    }
}

/// Candidate slug names derived from a skill's pack identity, used by
/// `tag_facets` to detect redundant source-pack tags (e.g. `paperthin`,
/// `first-four-hours`, `hermes-acumatica`, `warp-common-skills`).
pub(crate) fn pack_slug_candidates(identity: &PackIdentity) -> Vec<String> {
    let mut slugs = Vec::new();
    let mut push = |value: String| {
        let norm = value.trim().to_ascii_lowercase();
        if !norm.is_empty() && !slugs.contains(&norm) {
            slugs.push(norm);
        }
    };

    if let Some(owner_repo) = &identity.owner_repo {
        let segments: Vec<&str> = owner_repo.split('/').filter(|s| !s.is_empty()).collect();
        if let Some(&repo) = segments.last() {
            push(repo.to_string());
        }
        if segments.len() >= 2 {
            let owner = segments[segments.len() - 2];
            let repo = segments[segments.len() - 1];
            push(format!("{owner}-{repo}"));
            push(format!("{owner}/{repo}"));
            // Common vendor suffixes like `warpdotdev` -> `warp` (`warp-common-skills`).
            for suffix in ["dotdev", "dev", "hq", "labs", "ai", "io"] {
                if let Some(short_owner) = owner.strip_suffix(suffix) {
                    if short_owner.len() >= 3 {
                        push(format!("{short_owner}-{repo}"));
                    }
                }
            }
        }
    } else if matches!(
        identity.pack_kind,
        PackKind::Site | PackKind::LocalImport | PackKind::LocalFolder
    ) && !identity.pack_key.starts_with("local:")
    {
        push(identity.pack_label.clone());
    }

    slugs
}

/// Compute the set of `skill_id`s that belong to at least one valid existing
/// preset (directly or transitively via `preset_includes`).
///
/// Because `preset_includes` only unions skills from existing presets, a skill
/// is in the union of all presets' effective sets if and only if it has a direct
/// row in `scenario_skills` whose `scenario_id` exists in `scenarios`. Joining
/// against `scenarios` ensures orphan rows never mask true dormancy.
pub fn compute_skills_in_any_preset(store: &SkillStore) -> Result<HashSet<String>> {
    let ids = store.in_read_transaction(|conn| {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT ss.skill_id
             FROM scenario_skills ss
             INNER JOIN scenarios s ON s.id = ss.scenario_id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<HashSet<String>>>()
    })?;
    Ok(ids)
}

/// Mirrors `src/lib/skillDeployments.ts::isDeploymentActive`.
pub fn is_deployment_active(deployment: &SkillDeploymentProjection) -> bool {
    deployment.is_effectively_enabled() && deployment.status == "ok"
}

/// True when a skill has at least one active deployment across all 5 `TargetKind`s.
pub fn is_skill_deployed(deployments: &[SkillDeploymentProjection]) -> bool {
    deployments.iter().any(is_deployment_active)
}

/// True Dormant (`F19`): `0` active deployments AND `0` direct/inherited presets.
pub fn is_skill_truly_dormant(is_deployed: bool, is_in_any_preset: bool) -> bool {
    !is_deployed && !is_in_any_preset
}

fn path_segments(key: &str) -> Vec<&str> {
    key.strip_prefix("path:")
        .unwrap_or(key)
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect()
}

/// Mirrors `src/lib/skillSource.ts::disambiguatePathLabels`: widens colliding
/// `path:` pack labels one parent segment at a time until distinct.
fn disambiguate_path_labels(groups: &mut [PackSummaryDto]) {
    let path_indices: Vec<usize> = groups
        .iter()
        .enumerate()
        .filter(|(_, g)| g.pack_key.starts_with("path:"))
        .map(|(i, _)| i)
        .collect();
    if path_indices.len() < 2 {
        return;
    }

    let mut depths: HashMap<usize, usize> = path_indices.iter().map(|&i| (i, 1)).collect();
    let label_at = |key: &str, take: usize| -> String {
        let parts = path_segments(key);
        let start = parts.len().saturating_sub(take);
        let joined = parts[start..].join("/");
        if joined.is_empty() {
            key.to_string()
        } else {
            joined
        }
    };

    loop {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let current: Vec<(usize, String)> = path_indices
            .iter()
            .map(|&i| {
                let lbl = label_at(&groups[i].pack_key, depths[&i]);
                *counts.entry(lbl.clone()).or_insert(0) += 1;
                (i, lbl)
            })
            .collect();

        let mut widened = false;
        for (idx, lbl) in current {
            if counts.get(&lbl).copied().unwrap_or(0) < 2 {
                continue;
            }
            let total_parts = path_segments(&groups[idx].pack_key).len();
            let depth = depths.get_mut(&idx).unwrap();
            if *depth < total_parts {
                *depth += 1;
                widened = true;
            }
        }
        if !widened {
            break;
        }
    }

    for idx in path_indices {
        groups[idx].pack_label = label_at(&groups[idx].pack_key, depths[&idx]);
    }
}

/// Pure pack summarizer over pre-loaded library inputs.
#[allow(clippy::too_many_arguments)]
pub fn summarize_packs_from_inputs(
    skills: &[SkillRecord],
    deployments_by_skill: &HashMap<String, Vec<SkillDeploymentProjection>>,
    skills_in_any_preset: &HashSet<String>,
    evaluated_skill_ids: &HashSet<String>,
    watched_moved_skill_ids: &HashSet<String>,
    hermes_used_skill_ids: &HashSet<String>,
    pack_notes: &HashMap<String, String>,
) -> Vec<PackSummaryDto> {
    let mut by_key: HashMap<String, PackSummaryDto> = HashMap::new();

    for skill in skills {
        let identity = derive_skill_pack(skill);
        let entry = by_key
            .entry(identity.pack_key.clone())
            .or_insert_with(|| PackSummaryDto {
                pack_key: identity.pack_key.clone(),
                pack_label: identity.pack_label.clone(),
                pack_kind: identity.pack_kind,
                total_count: 0,
                deployed_count: 0,
                undeployed_count: 0,
                in_preset_count: 0,
                dormant_count: 0,
                error_count: 0,
                evaluated_count: 0,
                watched_moved_count: 0,
                hermes_used_count: 0,
                curation_note: pack_notes.get(&identity.pack_key).cloned(),
                skill_ids: Vec::new(),
            });

        let deployments = deployments_by_skill
            .get(&skill.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let deployed = is_skill_deployed(deployments);
        let in_preset = skills_in_any_preset.contains(&skill.id);
        let dormant = is_skill_truly_dormant(deployed, in_preset);

        entry.total_count += 1;
        if deployed {
            entry.deployed_count += 1;
        } else {
            entry.undeployed_count += 1;
        }
        if in_preset {
            entry.in_preset_count += 1;
        }
        if dormant {
            entry.dormant_count += 1;
        }
        if matches!(
            skill.update_status.as_str(),
            "error" | "source_gone" | "source_unreachable" | "source_missing"
        ) {
            entry.error_count += 1;
        }
        if evaluated_skill_ids.contains(&skill.id) {
            entry.evaluated_count += 1;
        }
        if watched_moved_skill_ids.contains(&skill.id) {
            entry.watched_moved_count += 1;
        }
        if hermes_used_skill_ids.contains(&skill.id) {
            entry.hermes_used_count += 1;
        }
        entry.skill_ids.push(skill.id.clone());
    }

    let mut summaries: Vec<PackSummaryDto> = by_key.into_values().collect();
    disambiguate_path_labels(&mut summaries);

    for summary in &mut summaries {
        summary.skill_ids.sort();
    }

    summaries.sort_by(|a, b| {
        let a_unknown = a.pack_kind == PackKind::Unknown;
        let b_unknown = b.pack_kind == PackKind::Unknown;
        a_unknown
            .cmp(&b_unknown)
            .then_with(|| b.total_count.cmp(&a.total_count))
            .then_with(|| {
                a.pack_label
                    .to_ascii_lowercase()
                    .cmp(&b.pack_label.to_ascii_lowercase())
            })
            .then_with(|| a.pack_key.cmp(&b.pack_key))
    });

    summaries
}

/// Summarize packs using caller-provided `skills`, authoritative `projections`,
/// and optional precomputed `hermes_usage` and `pack_notes` so callers reuse one
/// consistent snapshot without redundant DB or filesystem scans (`AGY-W10-W2-1`,
/// `AGY-W10-W2-7`, `CODEX-W10-W2-1`, `CODEX-W10-W2-8`).
pub fn summarize_packs_with_projections(
    store: &SkillStore,
    skills: &[SkillRecord],
    projections: &[SkillDeploymentProjection],
    preloaded_hermes_usage: Option<&HashMap<String, usage_signals::HermesUsageSummary>>,
    preloaded_pack_notes: Option<&HashMap<String, String>>,
) -> Result<Vec<PackSummaryDto>> {
    let mut deployments_by_skill: HashMap<String, Vec<SkillDeploymentProjection>> = HashMap::new();
    for proj in projections {
        deployments_by_skill
            .entry(proj.skill_id.clone())
            .or_default()
            .push(proj.clone());
    }

    let skills_in_any_preset = compute_skills_in_any_preset(store)?;
    let evaluated_skill_ids: HashSet<String> = store
        .latest_evaluation_summaries()?
        .into_iter()
        .map(|s| s.skill_id)
        .collect();
    let watched_moved_skill_ids: HashSet<String> = watched_upstreams::batch::markers(store)
        .into_iter()
        .filter(|m| m.moved_count > 0)
        .map(|m| m.skill_id)
        .collect();
    let owned_usage;
    let usage_ref = match preloaded_hermes_usage {
        Some(map) => map,
        None => {
            owned_usage = usage_signals::collect_hermes_usage_for_skills(store, skills);
            &owned_usage
        }
    };
    let hermes_used_skill_ids: HashSet<String> = usage_ref
        .iter()
        .filter(|(_, summary)| summary.use_count > 0)
        .map(|(skill_id, _)| skill_id.clone())
        .collect();
    let owned_pack_notes;
    let pack_notes_ref = match preloaded_pack_notes {
        Some(notes) => notes,
        None => {
            owned_pack_notes = curation_notes::curation_notes_map_strict(CurationNoteScope::Pack)?;
            &owned_pack_notes
        }
    };

    Ok(summarize_packs_from_inputs(
        skills,
        &deployments_by_skill,
        &skills_in_any_preset,
        &evaluated_skill_ids,
        &watched_moved_skill_ids,
        &hermes_used_skill_ids,
        pack_notes_ref,
    ))
}

/// Load all required library signals from `store` and return sorted pack summaries.
pub fn summarize_packs(store: &SkillStore) -> Result<Vec<PackSummaryDto>> {
    let skills = store.get_all_skills()?;
    let projections = store.list_all_skill_deployment_projections()?;
    summarize_packs_with_projections(store, &skills, &projections, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::skill_store::ScenarioRecord;
    use crate::core::target_registry::{DeploymentRecord, DeploymentTargetRecord, TargetKind};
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
            central_repo::set_test_home_dir_override(None);
            usage_signals::clear_cache_for_tests();
        }
    }

    fn test_repo() -> TestRepo {
        let lock = central_repo::test_base_dir_lock();
        usage_signals::clear_cache_for_tests();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        central_repo::set_test_base_dir_override(Some(base.clone()));
        central_repo::set_test_home_dir_override(Some(home));
        std::fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestRepo {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn skill(
        id: &str,
        source_type: &str,
        source_ref: Option<&str>,
        source_ref_resolved: Option<&str>,
    ) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: source_type.to_string(),
            source_ref: source_ref.map(str::to_string),
            source_ref_resolved: source_ref_resolved.map(str::to_string),
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: format!("/lib/skills/{id}"),
            content_hash: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            status: "ok".to_string(),
            update_status: "up_to_date".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    #[test]
    fn normalizes_git_https_ssh_shorthand_and_subpath_urls_to_one_canonical_pack() {
        let variants = [
            skill("s1", "git", Some("https://github.com/MattPocock/skills"), None),
            skill("s2", "git", Some("https://github.com/mattpocock/skills.git"), None),
            skill("s3", "git", Some("git@github.com:mattpocock/skills.git"), None),
            skill(
                "s4",
                "git",
                Some("https://github.com/mattpocock/skills/tree/main/skills/tdd"),
                None,
            ),
            skill(
                "s5",
                "git",
                Some("raw-ref"),
                Some("https://github.com/mattpocock/skills.git#main"),
            ),
            skill("s6", "git", Some("mattpocock/skills"), None),
        ];

        for rec in &variants {
            let pack = derive_skill_pack(rec);
            assert_eq!(pack.pack_key, "repo:github.com/mattpocock/skills", "{}", rec.id);
            assert_eq!(pack.pack_label, "mattpocock/skills", "{}", rec.id);
            assert_eq!(pack.pack_kind, PackKind::Repo);
            assert_eq!(pack.host.as_deref(), Some("github.com"));
            assert_eq!(pack.owner_repo.as_deref(), Some("mattpocock/skills"));
        }

        // Non-GitHub host keeps host in label.
        let gitlab = derive_skill_pack(&skill(
            "g1",
            "git",
            Some("https://gitlab.example.com/team/sub/repo/-/tree/main/skills/a"),
            None,
        ));
        assert_eq!(gitlab.pack_key, "repo:gitlab.example.com/team/sub/repo");
        assert_eq!(gitlab.pack_label, "gitlab.example.com/team/sub/repo");
    }

    #[test]
    fn normalizes_skillssh_site_import_local_and_unknown_packs() {
        let ssh = derive_skill_pack(&skill(
            "s1",
            "skillssh",
            Some("softaworks/agent-toolkit/skill-judge"),
            None,
        ));
        assert_eq!(ssh.pack_key, "repo:github.com/softaworks/agent-toolkit");
        assert_eq!(ssh.pack_label, "softaworks/agent-toolkit");

        let site = derive_skill_pack(&skill(
            "s2",
            "well-known",
            Some("https://skills.sh/site/docs.example.com/my-skill"),
            None,
        ));
        assert_eq!(site.pack_key, "site:docs.example.com");
        assert_eq!(site.pack_kind, PackKind::Site);

        let local_path = derive_skill_pack(&skill("s3", "local", Some("C:\\work\\my-skills"), None));
        assert_eq!(local_path.pack_key, "path:C:/work/my-skills");
        assert_eq!(local_path.pack_label, "my-skills");
        assert_eq!(local_path.pack_kind, PackKind::LocalFolder);

        let mut detached_import = skill("s4", "import", Some("/lib/skills/s4"), None);
        detached_import.central_path = "/lib/skills/s4".to_string();
        let imp = derive_skill_pack(&detached_import);
        assert_eq!(imp.pack_key, "local:import");
        assert_eq!(imp.pack_kind, PackKind::LocalImport);

        let unk = derive_skill_pack(&skill("s5", "mystery", None, None));
        assert_eq!(unk.pack_key, "unknown");
        assert_eq!(unk.pack_kind, PackKind::Unknown);
    }

    #[test]
    fn true_dormancy_separates_preset_assigned_skills_from_truly_dormant_and_ignores_orphans() {
        let repo = test_repo();
        let now = chrono::Utc::now().timestamp_millis();

        for id in ["deployed", "in-preset", "dormant"] {
            let mut s = skill(id, "git", Some("https://github.com/acme/pack.git"), None);
            s.central_path = central_repo::skills_dir()
                .join(id)
                .to_string_lossy()
                .to_string();
            repo.store.insert_skill(&s).unwrap();
        }

        repo.store
            .insert_scenario(&ScenarioRecord {
                id: "p1".to_string(),
                name: "UX".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        repo.store.add_skill_to_scenario("p1", "in-preset").unwrap();

        repo.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:codex".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "codex".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Codex".to_string(),
                skills_dir: "/tmp/codex/skills".to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "test".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        repo.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-1".to_string(),
                skill_id: "deployed".to_string(),
                target_id: "global:codex".to_string(),
                relative_path: "deployed".to_string(),
                target_path: "/tmp/codex/skills/deployed".to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        curation_notes::set_curation_note(
            CurationNoteScope::Pack,
            "repo:github.com/acme/pack",
            "Pack audit note",
        )
        .unwrap();

        let summaries = summarize_packs(&repo.store).unwrap();
        assert_eq!(summaries.len(), 1);
        let p = &summaries[0];
        assert_eq!(p.pack_key, "repo:github.com/acme/pack");
        assert_eq!(p.total_count, 3);
        assert_eq!(p.deployed_count, 1);
        assert_eq!(p.undeployed_count, 2);
        assert_eq!(p.in_preset_count, 1);
        assert_eq!(p.dormant_count, 1);
        assert_eq!(p.curation_note.as_deref(), Some("Pack audit note"));
    }

    #[test]
    fn site_port_equivalence_unknown_source_type_and_source_missing_error_count() {
        // Shared equivalence table matching `src/lib/skillSource.ts` URL.host rules.
        let cases: &[(&str, &str, &str, PackKind)] = &[
            (
                "well-known",
                "http://example.com:80/skill",
                "site:example.com",
                PackKind::Site,
            ),
            (
                "well-known",
                "http://example.com:0080/skill",
                "site:example.com",
                PackKind::Site,
            ),
            (
                "well-known",
                "https://example.com:443/skill",
                "site:example.com",
                PackKind::Site,
            ),
            (
                "well-known",
                "https://example.com:0443/skill",
                "site:example.com",
                PackKind::Site,
            ),
            (
                "well-known",
                "https://example.com:8443/skill",
                "site:example.com:8443",
                PackKind::Site,
            ),
            (
                "well-known",
                "https://example.com:08443/skill",
                "site:example.com:8443",
                PackKind::Site,
            ),
            (
                "well-known",
                "https://[::1]:443/skill",
                "site:[::1]",
                PackKind::Site,
            ),
            (
                "well-known",
                "https://[2001:db8::1]:8443/skill",
                "site:[2001:db8::1]:8443",
                PackKind::Site,
            ),
            (
                "well-known",
                "http://registry.local:9000/skill",
                "site:registry.local:9000",
                PackKind::Site,
            ),
            (
                "git",
                "https://github.com/",
                "unknown",
                PackKind::Unknown,
            ),
            (
                "custom-unrecognized",
                "https://example.com/some/skill",
                "unknown",
                PackKind::Unknown,
            ),
            (
                "git",
                "https://github.com/owner/repo/blob/main/skills/foo/SKILL.md",
                "repo:github.com/owner/repo",
                PackKind::Repo,
            ),
        ];
        for (source_type, source_ref, expected_key, expected_kind) in cases {
            let rec = skill("s", source_type, Some(source_ref), None);
            let pack = derive_skill_pack(&rec);
            assert_eq!(pack.pack_key, *expected_key, "{source_type} {source_ref}");
            assert_eq!(pack.pack_kind, *expected_kind, "{source_type} {source_ref}");
        }

        // `source_missing` is counted in `PackSummaryDto.error_count`.
        let mut missing_skill = skill("m1", "local", Some("/tmp/gone"), None);
        missing_skill.update_status = "source_missing".to_string();
        let summaries = summarize_packs_from_inputs(
            &[missing_skill],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(summaries[0].error_count, 1);
    }

    #[test]
    fn summarize_packs_propagates_evaluation_and_curation_note_errors() {
        let repo = test_repo();
        let mut s = skill("s1", "git", Some("https://github.com/acme/repo.git"), None);
        s.central_path = central_repo::skills_dir()
            .join("s1")
            .to_string_lossy()
            .to_string();
        repo.store.insert_skill(&s).unwrap();

        // 1. Linked `.skills-manager` root causes curation-note error -> propagated as Err.
        let outside = repo._tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let meta_dir = crate::core::sync_metadata::metadata_dir();
        if meta_dir.exists() {
            std::fs::remove_dir_all(&meta_dir).unwrap();
        }
        #[cfg(windows)]
        junction::create(&outside, &meta_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &meta_dir).unwrap();
        assert!(summarize_packs(&repo.store).is_err());

        // Restore real metadata dir.
        #[cfg(windows)]
        junction::delete(&meta_dir).unwrap();
        #[cfg(unix)]
        std::fs::remove_file(&meta_dir).unwrap();
        std::fs::create_dir_all(&meta_dir).unwrap();

        // 2. Individual corrupt pack curation note -> propagated as Err (`CODEX-W10-W1-13`).
        let corrupt_pack_note = meta_dir.join("fork-pack-note.0123456789abcdef.json");
        std::fs::write(&corrupt_pack_note, "{ corrupt json").unwrap();
        assert!(summarize_packs(&repo.store).is_err());
        std::fs::remove_file(&corrupt_pack_note).unwrap();

        // 3. Individual ownership-mismatched pack curation note -> propagated as Err (`CODEX-W10-W1-13`).
        let wrong_owner_note = meta_dir.join("fork-pack-note.0123456789abcdef.json");
        std::fs::write(
            &wrong_owner_note,
            r#"{"schema_version":1,"scope":"pack","target_key":"repo:github.com/acme/repo","note":"mismatch","updated_at":1}"#,
        )
        .unwrap();
        assert!(summarize_packs(&repo.store).is_err());
        std::fs::remove_file(&wrong_owner_note).unwrap();

        // 4. Broken `skill_evaluations` table -> propagated as Err.
        repo.store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "DROP TABLE skill_evaluations;
                     CREATE TABLE skill_evaluations (broken INTEGER);",
                )
            })
            .unwrap();
        assert!(summarize_packs(&repo.store).is_err());
    }

    #[test]
    fn r1_canonical_pack_key_validator_accepts_canonical_and_rejects_raw_urls_and_typos() {
        for valid in [
            "unknown",
            "local:import",
            "local:folder",
            "repo:git.example.com/tools",
            "repo:github.com/acme/tools",
            "repo:github.com/team/tools.git",
            "repo:github.com/team/.git",
            "repo:gitlab.com/group/sub/repo",
            "site:example.com",
            "site:example.org:0",
            "site:example.org:443",
            "site:example.org:80",
            "site:example.com:8443",
            "site:example.org:65535",
            "site:[::1]",
            "site:[::1]:8443",
            "path:/home/user/skills",
            "path:C:/Users/dev/skills",
        ] {
            assert!(
                is_canonical_pack_key(valid),
                "expected canonical pack key to be accepted: {valid:?}"
            );
        }

        for invalid in [
            "",
            "   ",
            "https://github.com/acme/tools",
            "http://example.com",
            "github.com/acme/tools",
            "acme/tools",
            "Acem Tools",
            "typo-label",
            "repo:github.com/acme/tools.GIT",
            "repo:GitHub.com/acme/tools",
            "repo:github.com/",
            "repo:github.com/acme/tools?ref=main",
            "repo:github.com/acme/../tools",
            "site:example.com/path",
            "site:example.com:0443",
            "site:example.com:00",
            "site:EXAMPLE.COM",
            "site:https://example.com",
            "path:",
            "path:https://example.com/a",
            "path:/trailing/slash/",
            "path:C:\\windows\\slashes",
            "repo:github.com/acme/tools\n",
        ] {
            assert!(
                !is_canonical_pack_key(invalid),
                "expected non-canonical pack key to be rejected: {invalid:?}"
            );
        }

        // Every pack key produced by `derive_skill_pack` must round-trip through
        // `is_canonical_pack_key` (`CODEX-W10-W2-11`), preserving shipped Wave 1
        // and frontend `skillSource.ts:66` single `.git` suffix parity.
        let make_rec = |source_type: &str, source_ref: Option<&str>| SkillRecord {
            id: "s-rt".to_string(),
            name: "rt".to_string(),
            description: None,
            source_type: source_type.to_string(),
            source_ref: source_ref.map(str::to_string),
            source_ref_resolved: source_ref.map(str::to_string),
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: "/lib/s-rt".to_string(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "up_to_date".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        assert_eq!(
            derive_skill_pack(&make_rec("git", Some("https://github.com/team/tools.git"))).pack_key,
            "repo:github.com/team/tools"
        );
        assert_eq!(
            derive_skill_pack(&make_rec("git", Some("https://github.com/team/tools.git.git")))
                .pack_key,
            "repo:github.com/team/tools.git"
        );
        assert_eq!(
            derive_skill_pack(&make_rec(
                "git",
                Some("https://git.example.org/team/tools/.git")
            ))
            .pack_key,
            "repo:git.example.org/team/tools"
        );
        assert_eq!(
            derive_skill_pack(&make_rec("git", Some("https://git.example.org/.git"))).pack_key,
            "unknown"
        );
        assert_eq!(
            derive_skill_pack(&make_rec("git", Some("git@github.com:.git"))).pack_key,
            "unknown"
        );
        assert_eq!(
            derive_skill_pack(&make_rec("git", Some("git@github.com:team/.git.git"))).pack_key,
            "repo:github.com/team/.git"
        );

        let cases: &[(&str, Option<&str>)] = &[
            ("git", Some("https://git.example.com/tools.git")),
            ("git", Some("https://git.example.org/team/tools/.git")),
            ("git", Some("https://git.example.org/.git")),
            ("git", Some("https://github.com/team/tools.git.git")),
            ("git", Some("git@github.com:.git")),
            ("git", Some("git@github.com:team/.git")),
            ("git", Some("git@github.com:team/.git.git")),
            ("git", Some("https://github.com/acme/tools.git")),
            ("git", Some("https://gitlab.com/group/sub/tools.git")),
            ("well-known", Some("http://example.org:0/skill")),
            ("well-known", Some("http://example.org:443/skill")),
            ("well-known", Some("https://example.org:80/skill")),
            ("well-known", Some("https://example.org:0443/skill")),
            ("well-known", Some("https://example.org:65535/skill")),
            ("well-known", Some("https://[::1]:8443/skill")),
            ("import", Some("C:\\Users\\dev\\skills-pack")),
            ("import", Some("https://not-a-local-path.example.com/x")),
            ("import", None),
            ("local", None),
            ("unknown", None),
        ];
        for (source_type, source_ref) in cases {
            let rec = make_rec(source_type, *source_ref);
            let derived = derive_skill_pack(&rec);
            assert!(
                is_canonical_pack_key(&derived.pack_key),
                "derived pack_key {:?} from ({source_type:?}, {source_ref:?}) must pass is_canonical_pack_key",
                derived.pack_key
            );
        }
    }
}
