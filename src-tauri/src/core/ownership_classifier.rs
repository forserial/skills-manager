//! Deterministic ownership classifier for unmanaged skill entries on disk
//! (`B-8`, `A-5`, `A-6`).
//!
//! Shared by Sync Inbox scanning (`commands/inbox.rs`) and Effective Load
//! evaluation (`core/effective_load.rs`). Strictly read-only and never wakes
//! stopped WSL distributions: all WSL UNC paths are checked lexically before
//! any filesystem syscall.

use anyhow::Result;
use std::path::{Path, PathBuf};

use super::central_repo;
use super::content_hash;
use super::hermes_profiles::{self, BundledManifest, HubLockIndex};
use super::skill_identity::{self, NonWakingPathStatus};
use super::sync_engine::EntryKind;
use super::target_registry::{
    self, effective_home_dir, is_wsl_unc_path, normalize_relative_path, same_platform_path,
    strip_lexical_prefix, OwnershipClass, UserDisposition,
};

pub const OWNER_HINT_BROKEN_LINK: &str = "broken_link";
pub const OWNER_HINT_HERMES_BUNDLED: &str = "hermes_bundled";
pub const OWNER_HINT_HERMES_HUB: &str = "hermes_hub";
pub const OWNER_HINT_CODEX_SYSTEM: &str = "codex_system";
pub const OWNER_HINT_CLAUDE_SYNCED: &str = "claude_synced";
pub const OWNER_HINT_ORCA: &str = "orca";
pub const OWNER_HINT_HINDSIGHT: &str = "hindsight";
pub const OWNER_HINT_CUA_DRIVER: &str = "cua-driver";
pub const OWNER_HINT_DEV_OVERRIDE: &str = "dev_override";

const ORCA_SLUGS: &[&str] = &[
    "orca-cli",
    "orca-computer-use",
    "orca-linear",
    "orchestration",
];

const HINDSIGHT_SLUGS: &[&str] = &["hindsight-coding-agent", "hindsight-coding-agent-setup"];

/// Preloaded per-target context passed into [`classify_unmanaged_entry`] so
/// callers scanning a target root load manifests and directory paths once.
#[derive(Debug, Clone)]
pub struct OwnershipContext<'a> {
    pub target_root: &'a Path,
    pub bundled_manifest: Option<&'a BundledManifest>,
    pub hub_lock: Option<&'a HubLockIndex>,
    pub effective_home: Option<&'a Path>,
    pub central_skills_dir: Option<&'a Path>,
}

impl<'a> OwnershipContext<'a> {
    pub fn new(target_root: &'a Path) -> Self {
        Self {
            target_root,
            bundled_manifest: None,
            hub_lock: None,
            effective_home: None,
            central_skills_dir: None,
        }
    }

    pub fn with_bundled_manifest(mut self, manifest: &'a BundledManifest) -> Self {
        self.bundled_manifest = Some(manifest);
        self
    }

    pub fn with_hub_lock(mut self, hub_lock: &'a HubLockIndex) -> Self {
        self.hub_lock = Some(hub_lock);
        self
    }

    pub fn with_effective_home(mut self, home: &'a Path) -> Self {
        self.effective_home = Some(home);
        self
    }

    pub fn with_central_skills_dir(mut self, central_skills_dir: &'a Path) -> Self {
        self.central_skills_dir = Some(central_skills_dir);
        self
    }
}

/// Unmanaged entry observed on disk beneath a deployment target root.
#[derive(Debug, Clone)]
pub struct UnmanagedEntryInput<'a> {
    pub entry_path: &'a Path,
    /// Relative path beneath `target_root` (normalized to POSIX `/` internally).
    pub relative_path: &'a str,
    pub frontmatter_name: Option<&'a str>,
}

/// Concrete deterministic ownership decision produced when a vendor, broken-link,
/// or external-link rule matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedOwnership {
    pub ownership_class: OwnershipClass,
    pub owner_hint: String,
    pub default_disposition: UserDisposition,
}

/// Result of classifying one unmanaged entry on disk.
///
/// When `classification` is `None`, no deterministic vendor/link rule matched
/// and the caller should fall back to content-tree `LibraryIndex` matching
/// (`LibraryMatch` / `LibraryDiverged` / `AgentAuthored`) while preserving any
/// observed `link_target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnershipDecision {
    pub classification: Option<ClassifiedOwnership>,
    pub link_target: Option<String>,
    pub is_link: bool,
    pub is_dangling: bool,
    /// True when a non-shared third-party copy (for example a Hindsight copy
    /// under `~/.gemini/config/skills/`) diverges in content from its
    /// canonical shared copy under `<effective_home>/.agents/skills/<slug>`
    /// (Plan §4.5).
    pub diverged_from_canonical: bool,
}

impl OwnershipDecision {
    fn new(
        classification: Option<ClassifiedOwnership>,
        link_target: Option<String>,
        is_link: bool,
        is_dangling: bool,
    ) -> Self {
        Self {
            classification,
            link_target,
            is_link,
            is_dangling,
            diverged_from_canonical: false,
        }
    }
}

/// Strip Windows verbatim/NT device prefixes (`\\?\`, `\??\`, `\\?\UNC\`) from a
/// symlink or junction destination for clean storage and display.
pub fn clean_link_target_display(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
        .or_else(|| trimmed.strip_prefix(r"\??\UNC\"))
        .or_else(|| trimmed.strip_prefix(r"\??\unc\"))
    {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\??\"))
    {
        return rest.to_string();
    }
    trimmed.to_string()
}

/// Classify an unmanaged entry on disk using deterministic ownership rules.
///
/// Refuses immediately (before any filesystem syscall) when `target_root`,
/// `entry_path`, or any ancestor or leaf symlink hop points into a stopped WSL
/// distro or offline root (`R2-05`).
pub fn classify_unmanaged_entry(
    ctx: &OwnershipContext<'_>,
    input: &UnmanagedEntryInput<'_>,
) -> Result<OwnershipDecision> {
    let target_root_str = ctx.target_root.to_string_lossy();
    let entry_path_str = input.entry_path.to_string_lossy();
    skill_identity::ensure_path_not_offline(&target_root_str)?;
    skill_identity::ensure_path_not_offline(&entry_path_str)?;

    if let NonWakingPathStatus::UnavailableOffline { reason } =
        skill_identity::resolve_path_non_waking(ctx.target_root, true, true)
    {
        anyhow::bail!("{reason}");
    }

    let (validated_entry_path, entry_kind) =
        match skill_identity::resolve_path_non_waking(input.entry_path, false, true) {
            NonWakingPathStatus::UnavailableOffline { reason } => anyhow::bail!("{reason}"),
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                ..
            } => (resolved_path, entry_kind),
            NonWakingPathStatus::MissingTail { .. } => {
                (input.entry_path.to_path_buf(), EntryKind::Absent)
            }
            NonWakingPathStatus::Broken { .. } | NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return Ok(OwnershipDecision::new(
                    Some(ClassifiedOwnership {
                        ownership_class: OwnershipClass::BrokenLink,
                        owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                        default_disposition: UserDisposition::Inbox,
                    }),
                    None,
                    true,
                    true,
                ));
            }
            NonWakingPathStatus::IoError(msg) => anyhow::bail!("{msg}"),
        };

    let norm_rel = normalize_relative_path(input.relative_path);
    let slug = entry_slug(&norm_rel, input.entry_path);
    let is_link = matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction);

    let mut link_target: Option<String> = None;
    let mut resolved_link_path: Option<PathBuf> = None;

    if is_link {
        match skill_identity::resolve_path_non_waking(&validated_entry_path, true, false) {
            NonWakingPathStatus::UnavailableOffline { reason } => anyhow::bail!("{reason}"),
            NonWakingPathStatus::Broken {
                first_leaf_link_target,
            }
            | NonWakingPathStatus::HopLimitOrLoop {
                first_leaf_link_target,
            } => {
                let first_hop_display = first_leaf_link_target
                    .as_deref()
                    .map(clean_link_target_display);
                return Ok(OwnershipDecision::new(
                    Some(ClassifiedOwnership {
                        ownership_class: OwnershipClass::BrokenLink,
                        owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                        default_disposition: UserDisposition::Inbox,
                    }),
                    first_hop_display,
                    true,
                    true,
                ));
            }
            NonWakingPathStatus::MissingTail { .. } => {
                return Ok(OwnershipDecision::new(
                    Some(ClassifiedOwnership {
                        ownership_class: OwnershipClass::BrokenLink,
                        owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                        default_disposition: UserDisposition::Inbox,
                    }),
                    None,
                    true,
                    true,
                ));
            }
            NonWakingPathStatus::IoError(msg) => anyhow::bail!("{msg}"),
            NonWakingPathStatus::Resolved { resolved_path, .. } => {
                let final_path = skill_identity::canonicalize_existing_non_waking(&resolved_path)
                    .unwrap_or(resolved_path);
                skill_identity::ensure_path_not_offline(&final_path.to_string_lossy())?;
                link_target = Some(clean_link_target_display(&final_path));
                resolved_link_path = Some(final_path);
            }
        }
    }

    let owned_home: Option<PathBuf> = match ctx.effective_home {
        Some(home) => Some(home.to_path_buf()),
        None => effective_home_dir(),
    };
    let effective_home = owned_home.as_deref();

    // If a live symlink/junction points into the central library, leave
    // `classification: None` so callers reconcile it as a managed library link.
    let central_dir = ctx
        .central_skills_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(central_repo::skills_dir);
    let points_into_central = resolved_link_path
        .as_deref()
        .is_some_and(|resolved| is_path_inside_dir(resolved, &central_dir));
    if points_into_central {
        return Ok(OwnershipDecision::new(None, link_target, is_link, false));
    }

    // 1. Hermes `.bundled_manifest` (real directories only).
    if !is_link {
        if let Some(manifest) = ctx.bundled_manifest {
            if let Some(origin_hash) = manifest.lookup(input.frontmatter_name, &slug) {
                let untouched = origin_hash.is_some_and(|h| {
                    hermes_profiles::hermes_matches_origin_hash(&validated_entry_path, h)
                });
                let (ownership_class, default_disposition) = if untouched {
                    (OwnershipClass::VendorBundled, UserDisposition::ExternalOwned)
                } else {
                    (OwnershipClass::VendorBundledEdited, UserDisposition::Inbox)
                };
                return Ok(OwnershipDecision::new(
                    Some(ClassifiedOwnership {
                        ownership_class,
                        owner_hint: OWNER_HINT_HERMES_BUNDLED.to_string(),
                        default_disposition,
                    }),
                    link_target,
                    is_link,
                    false,
                ));
            }
        }
    }

    // 2. Hermes `.hub/lock.json`.
    if let Some(hub_lock) = ctx.hub_lock {
        if hub_lock.is_hub_installed(&norm_rel, input.frontmatter_name, &slug) {
            return Ok(OwnershipDecision::new(
                Some(ClassifiedOwnership {
                    ownership_class: OwnershipClass::ThirdParty,
                    owner_hint: OWNER_HINT_HERMES_HUB.to_string(),
                    default_disposition: UserDisposition::ExternalOwned,
                }),
                link_target,
                is_link,
                false,
            ));
        }
    }

    // 3. Codex `.system/` bundled skills.
    if is_codex_system_entry(&target_root_str, &norm_rel) {
        return Ok(OwnershipDecision::new(
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::VendorBundled,
                owner_hint: OWNER_HINT_CODEX_SYSTEM.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            false,
        ));
    }

    // 4. Claude `synced/` managed bundles.
    if is_claude_synced_entry(&target_root_str, &norm_rel) {
        return Ok(OwnershipDecision::new(
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_CLAUDE_SYNCED.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            false,
        ));
    }

    // 5. Orca skills (in `~/.agents/skills`, or links into `~/.agents/skills/{orca-*,orchestration}`
    //    or Orca program resources).
    if is_orca_entry(
        &slug,
        &target_root_str,
        resolved_link_path.as_deref(),
        effective_home,
    ) {
        return Ok(OwnershipDecision::new(
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_ORCA.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            false,
        ));
    }

    // 6. Hindsight coding-agent skills (real directory or link), with Plan §4.5
    //    content-divergence comparison against canonical `~/.agents/skills/<slug>`.
    if is_hindsight_entry(&slug, input.frontmatter_name) {
        let mut decision = OwnershipDecision::new(
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_HINDSIGHT.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            false,
        );
        if !is_link {
            decision.diverged_from_canonical = check_hindsight_diverged_from_shared(
                &validated_entry_path,
                &slug,
                input.frontmatter_name,
                effective_home,
            );
        }
        return Ok(decision);
    }

    // 7. cua-driver (strictly bound to validated final link destination under
    //    `<home>/.cua-driver`, never an intermediate vendor hop, `R2-03`).
    if is_cua_driver_entry(resolved_link_path.as_deref(), effective_home) {
        return Ok(OwnershipDecision::new(
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_CUA_DRIVER.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            false,
        ));
    }

    // 8. Remaining external symlinks/junctions pointing outside the central library.
    if is_link {
        return Ok(OwnershipDecision::new(
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_DEV_OVERRIDE.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            true,
            false,
        ));
    }

    // 9. Fallback: let caller run `LibraryIndex` content classification.
    Ok(OwnershipDecision::new(None, link_target, false, false))
}

fn entry_slug(norm_rel: &str, entry_path: &Path) -> String {
    norm_rel
        .rsplit('/')
        .find(|seg| !seg.is_empty())
        .map(str::to_string)
        .or_else(|| {
            entry_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
        })
        .unwrap_or_default()
}

fn safe_canonicalize_non_waking(path: &Path) -> PathBuf {
    skill_identity::canonicalize_existing_non_waking(path).unwrap_or_else(|| path.to_path_buf())
}

fn is_path_inside_dir(candidate: &Path, dir: &Path) -> bool {
    let dir_canonical = safe_canonicalize_non_waking(dir);
    let cand_str = candidate.to_string_lossy();
    let dir_str = dir.to_string_lossy();
    let dir_canon_str = dir_canonical.to_string_lossy();

    same_platform_path(&cand_str, &dir_str)
        || same_platform_path(&cand_str, &dir_canon_str)
        || strip_lexical_prefix(&cand_str, &dir_str).is_some()
        || strip_lexical_prefix(&cand_str, &dir_canon_str).is_some()
}

/// Probe actual filesystem case sensitivity on the nearest existing validated
/// directory ancestor (never assuming all macOS volumes are case-insensitive,
/// and never waking stopped WSL shares, `R2-03`).
fn is_case_insensitive_path(path_str: &str) -> bool {
    if is_wsl_unc_path(path_str) {
        return false;
    }
    match skill_identity::resolve_path_non_waking(Path::new(path_str), true, true) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => target_registry::dir_uses_case_insensitive_fs(&resolved_path.to_string_lossy()),
        NonWakingPathStatus::Resolved { resolved_path, .. } => resolved_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| target_registry::dir_uses_case_insensitive_fs(&p.to_string_lossy()))
            .unwrap_or(cfg!(windows)),
        NonWakingPathStatus::MissingTail {
            existing_ancestor, ..
        } if !existing_ancestor.as_os_str().is_empty() => {
            target_registry::dir_uses_case_insensitive_fs(&existing_ancestor.to_string_lossy())
        }
        _ => cfg!(windows),
    }
}

fn platform_segments(path_str: &str) -> Vec<String> {
    path_str
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn segment_matches(actual: &str, expected: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        actual.eq_ignore_ascii_case(expected)
    } else {
        actual == expected
    }
}

fn path_contains_contiguous_segments(
    path_str: &str,
    needle: &[&str],
    case_insensitive: bool,
) -> bool {
    let segs = platform_segments(path_str);
    segs.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle)
            .all(|(actual, expected)| segment_matches(actual, expected, case_insensitive))
    })
}

fn path_ends_with_segments(path_str: &str, suffix: &[&str], case_insensitive: bool) -> bool {
    let segs = platform_segments(path_str);
    if segs.len() < suffix.len() {
        return false;
    }
    segs[segs.len() - suffix.len()..]
        .iter()
        .zip(suffix)
        .all(|(actual, expected)| segment_matches(actual, expected, case_insensitive))
}

fn first_rel_segment(norm_rel: &str) -> &str {
    norm_rel.split('/').next().unwrap_or("")
}

fn is_codex_system_entry_with_case(
    target_root_str: &str,
    norm_rel: &str,
    case_insensitive: bool,
) -> bool {
    path_contains_contiguous_segments(
        target_root_str,
        &[".codex", "skills", ".system"],
        case_insensitive,
    ) || (path_ends_with_segments(target_root_str, &[".codex", "skills"], case_insensitive)
        && segment_matches(first_rel_segment(norm_rel), ".system", case_insensitive))
}

fn is_codex_system_entry(target_root_str: &str, norm_rel: &str) -> bool {
    is_codex_system_entry_with_case(
        target_root_str,
        norm_rel,
        is_case_insensitive_path(target_root_str),
    )
}

fn is_claude_synced_entry_with_case(
    target_root_str: &str,
    norm_rel: &str,
    case_insensitive: bool,
) -> bool {
    path_contains_contiguous_segments(
        target_root_str,
        &[".claude", "skills", "synced"],
        case_insensitive,
    ) || (path_ends_with_segments(target_root_str, &[".claude", "skills"], case_insensitive)
        && norm_rel.contains('/')
        && segment_matches(first_rel_segment(norm_rel), "synced", case_insensitive))
}

fn is_claude_synced_entry(target_root_str: &str, norm_rel: &str) -> bool {
    is_claude_synced_entry_with_case(
        target_root_str,
        norm_rel,
        is_case_insensitive_path(target_root_str),
    )
}

fn is_orca_slug(slug: &str) -> bool {
    ORCA_SLUGS
        .iter()
        .any(|candidate| slug.eq_ignore_ascii_case(candidate))
}

fn is_orca_target_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("orca-") || lower == "orchestration"
}

fn is_orca_entry(
    slug: &str,
    target_root_str: &str,
    resolved_link_path: Option<&Path>,
    effective_home: Option<&Path>,
) -> bool {
    let shared_agents_dir = effective_home.map(|home| home.join(".agents").join("skills"));

    if is_orca_slug(slug) {
        if let Some(ref shared_dir) = shared_agents_dir {
            let shared_canon = safe_canonicalize_non_waking(shared_dir);
            if same_platform_path(target_root_str, &shared_dir.to_string_lossy())
                || same_platform_path(target_root_str, &shared_canon.to_string_lossy())
            {
                return true;
            }
        }
    }

    if let Some(resolved) = resolved_link_path {
        let resolved_str = resolved.to_string_lossy();
        if let Some(ref shared_dir) = shared_agents_dir {
            let shared_canon = safe_canonicalize_non_waking(shared_dir);
            let rel_under_shared =
                strip_lexical_prefix(&resolved_str, &shared_dir.to_string_lossy()).or_else(|| {
                    strip_lexical_prefix(&resolved_str, &shared_canon.to_string_lossy())
                });
            if let Some(rel) = rel_under_shared {
                let norm_rel = normalize_relative_path(&rel);
                let top = first_rel_segment(&norm_rel);
                if is_orca_target_name(top) {
                    return true;
                }
            }
        }

        if path_contains_contiguous_segments(&resolved_str, &["orca", "resources"], true)
            || path_contains_contiguous_segments(
                &resolved_str,
                &["orca.app", "contents", "resources"],
                true,
            )
        {
            return true;
        }
    }

    false
}

fn is_hindsight_entry(slug: &str, frontmatter_name: Option<&str>) -> bool {
    HINDSIGHT_SLUGS.iter().any(|candidate| {
        slug.eq_ignore_ascii_case(candidate)
            || frontmatter_name.is_some_and(|name| name.eq_ignore_ascii_case(candidate))
    })
}

fn check_hindsight_diverged_from_shared(
    entry_path: &Path,
    slug: &str,
    frontmatter_name: Option<&str>,
    effective_home: Option<&Path>,
) -> bool {
    let Some(home) = effective_home else {
        return false;
    };
    let shared_dir = home.join(".agents").join("skills");
    if skill_identity::is_offline_or_stopped_wsl_path(&shared_dir.to_string_lossy()).is_some()
        || is_path_inside_dir(entry_path, &shared_dir)
    {
        return false;
    }

    let mut candidates = Vec::with_capacity(2);
    if !slug.is_empty() {
        candidates.push(shared_dir.join(slug));
    }
    if let Some(name) = frontmatter_name {
        if !name.is_empty() && !name.eq_ignore_ascii_case(slug) {
            candidates.push(shared_dir.join(name));
        }
    }

    let Some(canonical_path) = candidates.into_iter().find_map(|candidate| {
        match skill_identity::resolve_path_non_waking(&candidate, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => Some(resolved_path),
            _ => None,
        }
    }) else {
        return false;
    };

    match (
        content_hash::hash_directory(entry_path),
        content_hash::hash_directory(&canonical_path),
    ) {
        (Ok(entry_hash), Ok(shared_hash)) => entry_hash != shared_hash,
        _ => false,
    }
}

fn is_cua_driver_entry(
    resolved_link_path: Option<&Path>,
    effective_home: Option<&Path>,
) -> bool {
    let Some(home) = effective_home else {
        return false;
    };
    let cua_root = home.join(".cua-driver");
    resolved_link_path.is_some_and(|resolved| is_path_inside_dir(resolved, &cua_root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use std::fs;

    fn create_skill_dir(path: &Path, name: &str) {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test\n---\n# {name}\n"),
        )
        .unwrap();
    }

    fn create_dir_link(src: &Path, dst: &Path) {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(src, dst).is_err() {
                junction::create(src, dst).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst).unwrap();
        }
    }

    #[test]
    fn classifies_dangling_link_as_broken_link_in_inbox() {
        let scratch = Scratch::new();
        let target_root = scratch.path().join("home/.claude/skills");
        let gone_src = scratch.path().join("gone-skill");
        let link_path = target_root.join("broken-one");

        create_skill_dir(&gone_src, "broken-one");
        create_dir_link(&gone_src, &link_path);
        fs::remove_dir_all(&gone_src).unwrap();

        let ctx = OwnershipContext::new(&target_root);
        let decision = classify_unmanaged_entry(
            &ctx,
            &UnmanagedEntryInput {
                entry_path: &link_path,
                relative_path: "broken-one",
                frontmatter_name: None,
            },
        )
        .unwrap();

        assert!(decision.is_link);
        assert!(decision.is_dangling);
        assert!(decision
            .link_target
            .as_deref()
            .is_some_and(|t| t.contains("gone-skill")));
        assert_eq!(
            decision.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::BrokenLink,
                owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                default_disposition: UserDisposition::Inbox,
            })
        );
    }

    #[cfg(windows)]
    #[test]
    fn classifies_dangling_windows_junction_as_broken_link() {
        let scratch = Scratch::new();
        let target_root = scratch.path().join("home/.claude/skills");
        let gone_src = scratch.path().join("gone-junction-target");
        let link_path = target_root.join("dangling-junction");

        create_skill_dir(&gone_src, "dangling-junction");
        fs::create_dir_all(&target_root).unwrap();
        junction::create(&gone_src, &link_path).unwrap();
        fs::remove_dir_all(&gone_src).unwrap();

        let ctx = OwnershipContext::new(&target_root);
        let decision = classify_unmanaged_entry(
            &ctx,
            &UnmanagedEntryInput {
                entry_path: &link_path,
                relative_path: "dangling-junction",
                frontmatter_name: None,
            },
        )
        .unwrap();

        assert!(decision.is_link);
        assert!(decision.is_dangling);
        assert!(decision
            .link_target
            .as_deref()
            .is_some_and(|t| !t.starts_with(r"\\?\") && t.contains("gone-junction-target")));
        assert_eq!(
            decision.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::BrokenLink,
                owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                default_disposition: UserDisposition::Inbox,
            })
        );
    }

    #[test]
    fn classifies_hermes_bundled_and_hub_entries() {
        let scratch = Scratch::new();
        let hermes_skills = scratch.path().join("home/.hermes/skills");
        let untouched = hermes_skills.join("mlops/stock-skill");
        let edited = hermes_skills.join("mlops/edited-skill");
        let hub_skill = hermes_skills.join("community/hub-tool");

        create_skill_dir(&untouched, "stock-skill");
        create_skill_dir(&edited, "edited-skill");
        create_skill_dir(&hub_skill, "hub-tool");

        let stock_hash = hermes_profiles::hermes_dir_hash(&untouched, "/", false).unwrap();
        let manifest = BundledManifest::parse(&format!(
            "stock-skill:{stock_hash}\nedited-skill:00000000000000000000000000000000\n"
        ));
        let hub_lock = HubLockIndex::parse(
            r#"{"installed":{"community/hub-tool":{"install_path":"community/hub-tool"}}}"#,
            &hermes_skills,
        );

        let ctx = OwnershipContext::new(&hermes_skills)
            .with_bundled_manifest(&manifest)
            .with_hub_lock(&hub_lock);

        let d_stock = classify_unmanaged_entry(
            &ctx,
            &UnmanagedEntryInput {
                entry_path: &untouched,
                relative_path: "mlops/stock-skill",
                frontmatter_name: Some("stock-skill"),
            },
        )
        .unwrap();
        assert_eq!(
            d_stock.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::VendorBundled,
                owner_hint: OWNER_HINT_HERMES_BUNDLED.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );

        let d_edited = classify_unmanaged_entry(
            &ctx,
            &UnmanagedEntryInput {
                entry_path: &edited,
                relative_path: "mlops/edited-skill",
                frontmatter_name: Some("edited-skill"),
            },
        )
        .unwrap();
        assert_eq!(
            d_edited.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::VendorBundledEdited,
                owner_hint: OWNER_HINT_HERMES_BUNDLED.to_string(),
                default_disposition: UserDisposition::Inbox,
            })
        );

        let d_hub = classify_unmanaged_entry(
            &ctx,
            &UnmanagedEntryInput {
                entry_path: &hub_skill,
                relative_path: "community/hub-tool",
                frontmatter_name: Some("hub-tool"),
            },
        )
        .unwrap();
        assert_eq!(
            d_hub.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_HERMES_HUB.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );
    }

    #[test]
    fn classifies_codex_system_and_claude_synced_entries() {
        let scratch = Scratch::new();
        let codex_root = scratch.path().join("home/.codex/skills");
        let codex_sys_entry = codex_root.join(".system/skill-creator");
        create_skill_dir(&codex_sys_entry, "skill-creator");

        let d_codex = classify_unmanaged_entry(
            &OwnershipContext::new(&codex_root),
            &UnmanagedEntryInput {
                entry_path: &codex_sys_entry,
                relative_path: ".system/skill-creator",
                frontmatter_name: Some("skill-creator"),
            },
        )
        .unwrap();
        assert_eq!(
            d_codex.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::VendorBundled,
                owner_hint: OWNER_HINT_CODEX_SYSTEM.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );

        let codex_sys_root = codex_root.join(".system");
        let d_codex_root = classify_unmanaged_entry(
            &OwnershipContext::new(&codex_sys_root),
            &UnmanagedEntryInput {
                entry_path: &codex_sys_entry,
                relative_path: "skill-creator",
                frontmatter_name: Some("skill-creator"),
            },
        )
        .unwrap();
        assert_eq!(
            d_codex_root.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::VendorBundled,
                owner_hint: OWNER_HINT_CODEX_SYSTEM.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );

        let claude_root = scratch.path().join("home/.claude/skills");
        let synced_entry = claude_root.join("synced/bucket-a/example");
        create_skill_dir(&synced_entry, "example");
        let d_claude = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_root),
            &UnmanagedEntryInput {
                entry_path: &synced_entry,
                relative_path: "synced/bucket-a/example",
                frontmatter_name: Some("example"),
            },
        )
        .unwrap();
        assert_eq!(
            d_claude.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_CLAUDE_SYNCED.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );
    }

    #[test]
    fn classifies_orca_hindsight_cua_driver_and_dev_override() {
        let scratch = Scratch::new();
        let home = scratch.path().join("home");
        let shared_agents = home.join(".agents/skills");
        let claude_skills = home.join(".claude/skills");
        let central_skills = central_repo::skills_dir();
        fs::create_dir_all(&central_skills).unwrap();

        // Orca real dir inside ~/.agents/skills
        let orca_shared = shared_agents.join("orca-cli");
        create_skill_dir(&orca_shared, "orca-cli");
        let d_orca_shared = classify_unmanaged_entry(
            &OwnershipContext::new(&shared_agents),
            &UnmanagedEntryInput {
                entry_path: &orca_shared,
                relative_path: "orca-cli",
                frontmatter_name: Some("orca-cli"),
            },
        )
        .unwrap();
        assert_eq!(
            d_orca_shared.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_ORCA.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );

        // Orca symlink inside ~/.claude/skills pointing to ~/.agents/skills/orca-cli
        let orca_link = claude_skills.join("orca-cli");
        create_dir_link(&orca_shared, &orca_link);
        let d_orca_link = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_skills),
            &UnmanagedEntryInput {
                entry_path: &orca_link,
                relative_path: "orca-cli",
                frontmatter_name: Some("orca-cli"),
            },
        )
        .unwrap();
        assert_eq!(
            d_orca_link.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_ORCA.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );
        assert!(d_orca_link.link_target.is_some());

        // Hindsight real directory anywhere
        let hindsight_dir = claude_skills.join("hindsight-coding-agent");
        create_skill_dir(&hindsight_dir, "hindsight-coding-agent");
        let d_hindsight = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_skills),
            &UnmanagedEntryInput {
                entry_path: &hindsight_dir,
                relative_path: "hindsight-coding-agent",
                frontmatter_name: Some("hindsight-coding-agent"),
            },
        )
        .unwrap();
        assert_eq!(
            d_hindsight.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_HINDSIGHT.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );

        // cua-driver link pointing into ~/.cua-driver
        let cua_src = home.join(".cua-driver/skills/computer");
        create_skill_dir(&cua_src, "computer");
        let cua_link = claude_skills.join("my-cua-alias");
        create_dir_link(&cua_src, &cua_link);
        let d_cua = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_skills),
            &UnmanagedEntryInput {
                entry_path: &cua_link,
                relative_path: "my-cua-alias",
                frontmatter_name: Some("computer"),
            },
        )
        .unwrap();
        assert_eq!(
            d_cua.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_CUA_DRIVER.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );

        // Dev override: link pointing to ~/git/readable-code (outside central_skills)
        let dev_repo = home.join("git/readable-code/skill");
        create_skill_dir(&dev_repo, "readable-code");
        let dev_link = shared_agents.join("readable-code");
        create_dir_link(&dev_repo, &dev_link);
        let d_dev = classify_unmanaged_entry(
            &OwnershipContext::new(&shared_agents),
            &UnmanagedEntryInput {
                entry_path: &dev_link,
                relative_path: "readable-code",
                frontmatter_name: Some("readable-code"),
            },
        )
        .unwrap();
        assert_eq!(
            d_dev.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_DEV_OVERRIDE.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            })
        );
        assert!(d_dev
            .link_target
            .as_deref()
            .is_some_and(|t| t.contains("readable-code")));

        // Central library link returns classification = None (caller reconciles as managed).
        let lib_skill = central_skills.join("managed-skill");
        create_skill_dir(&lib_skill, "managed-skill");
        let managed_link = claude_skills.join("managed-skill");
        create_dir_link(&lib_skill, &managed_link);
        let d_central = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_skills),
            &UnmanagedEntryInput {
                entry_path: &managed_link,
                relative_path: "managed-skill",
                frontmatter_name: Some("managed-skill"),
            },
        )
        .unwrap();
        assert_eq!(d_central.classification, None);
        assert!(d_central.is_link);
        assert!(d_central.link_target.is_some());

        // Plain unknown local dir returns classification = None (caller runs LibraryIndex).
        let plain_dir = claude_skills.join("user-authored");
        create_skill_dir(&plain_dir, "user-authored");
        let d_plain = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_skills),
            &UnmanagedEntryInput {
                entry_path: &plain_dir,
                relative_path: "user-authored",
                frontmatter_name: Some("user-authored"),
            },
        )
        .unwrap();
        assert_eq!(d_plain.classification, None);
        assert!(!d_plain.is_link);
        assert_eq!(d_plain.link_target, None);
    }

    struct RunningWslDistrosGuard;

    impl RunningWslDistrosGuard {
        fn set(distros: Vec<String>) -> Self {
            hermes_profiles::set_test_running_wsl_distros(Some(distros));
            Self
        }
    }

    impl Drop for RunningWslDistrosGuard {
        fn drop(&mut self) {
            hermes_profiles::set_test_running_wsl_distros(None);
        }
    }

    #[test]
    fn refuses_stopped_wsl_paths_lexically_without_touching_disk() {
        let _scratch = Scratch::new();
        let _wsl_guard = RunningWslDistrosGuard::set(vec!["openclaw".to_string()]);
        let stopped_root = PathBuf::from(r"\\wsl.localhost\hermes-stopped\home\me\.hermes\skills");
        let stopped_entry = stopped_root.join("my-skill");

        let err = classify_unmanaged_entry(
            &OwnershipContext::new(&stopped_root),
            &UnmanagedEntryInput {
                entry_path: &stopped_entry,
                relative_path: "my-skill",
                frontmatter_name: Some("my-skill"),
            },
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("currently stopped"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn provider_rules_anchor_to_target_roots_and_provenance() {
        let scratch = Scratch::new();
        let home = scratch.path().join("home");
        let hermes_skills = home.join(".hermes/skills");
        let shared_agents = home.join(".agents/skills");
        let claude_skills = home.join(".claude/skills");

        // User Hermes category `synced/demo` must NOT be misclassified as `claude_synced`.
        let hermes_synced = hermes_skills.join("synced/demo");
        create_skill_dir(&hermes_synced, "demo");
        let d_hermes_synced = classify_unmanaged_entry(
            &OwnershipContext::new(&hermes_skills).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &hermes_synced,
                relative_path: "synced/demo",
                frontmatter_name: Some("demo"),
            },
        )
        .unwrap();
        assert_eq!(d_hermes_synced.classification, None);

        // User skill literally named `synced` inside `~/.agents/skills` or top-level `~/.claude/skills/synced`.
        let shared_synced = shared_agents.join("synced");
        create_skill_dir(&shared_synced, "synced");
        let d_shared_synced = classify_unmanaged_entry(
            &OwnershipContext::new(&shared_agents).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &shared_synced,
                relative_path: "synced",
                frontmatter_name: Some("synced"),
            },
        )
        .unwrap();
        assert_eq!(d_shared_synced.classification, None);

        let claude_top_synced = claude_skills.join("synced");
        create_skill_dir(&claude_top_synced, "synced");
        let d_claude_top_synced = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_skills).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &claude_top_synced,
                relative_path: "synced",
                frontmatter_name: Some("synced"),
            },
        )
        .unwrap();
        assert_eq!(d_claude_top_synced.classification, None);

        // User Hermes category `.system/custom` must NOT be misclassified as `codex_system`.
        let hermes_dot_sys = hermes_skills.join(".system/custom");
        create_skill_dir(&hermes_dot_sys, "custom");
        let d_hermes_sys = classify_unmanaged_entry(
            &OwnershipContext::new(&hermes_skills).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &hermes_dot_sys,
                relative_path: ".system/custom",
                frontmatter_name: Some("custom"),
            },
        )
        .unwrap();
        assert_eq!(d_hermes_sys.classification, None);

        // Real directory named `cua-driver` (no link into ~/.cua-driver) -> classification None.
        let plain_cua = shared_agents.join("cua-driver");
        create_skill_dir(&plain_cua, "cua-driver");
        let d_plain_cua = classify_unmanaged_entry(
            &OwnershipContext::new(&shared_agents).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &plain_cua,
                relative_path: "cua-driver",
                frontmatter_name: Some("cua-driver"),
            },
        )
        .unwrap();
        assert_eq!(d_plain_cua.classification, None);

        // Symlink `cua-driver -> ~/git/cua-driver` -> `dev_override`, NOT `cua-driver`.
        let git_cua = home.join("git/cua-driver");
        create_skill_dir(&git_cua, "cua-driver");
        let dev_cua_link = claude_skills.join("cua-driver");
        create_dir_link(&git_cua, &dev_cua_link);
        let d_dev_cua = classify_unmanaged_entry(
            &OwnershipContext::new(&claude_skills).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &dev_cua_link,
                relative_path: "cua-driver",
                frontmatter_name: Some("cua-driver"),
            },
        )
        .unwrap();
        assert_eq!(
            d_dev_cua.classification.as_ref().map(|c| c.owner_hint.as_str()),
            Some(OWNER_HINT_DEV_OVERRIDE)
        );

        // Symlink `cua-driver -> ~/.cua-driver/skills/cua-driver` -> `cua-driver`.
        let vendor_cua = home.join(".cua-driver/skills/cua-driver");
        create_skill_dir(&vendor_cua, "cua-driver");
        let vendor_cua_link = home.join(".codex/skills/cua-driver");
        create_dir_link(&vendor_cua, &vendor_cua_link);
        let d_vendor_cua = classify_unmanaged_entry(
            &OwnershipContext::new(&home.join(".codex/skills")).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &vendor_cua_link,
                relative_path: "cua-driver",
                frontmatter_name: Some("cua-driver"),
            },
        )
        .unwrap();
        assert_eq!(
            d_vendor_cua.classification.as_ref().map(|c| c.owner_hint.as_str()),
            Some(OWNER_HINT_CUA_DRIVER)
        );
    }

    #[test]
    fn refuses_two_hop_symlink_into_stopped_wsl_distro_lexically() {
        let scratch = Scratch::new();
        let _wsl_guard = RunningWslDistrosGuard::set(vec!["openclaw".to_string()]);
        let target_root = scratch.path().join("home/.claude/skills");
        let intermediate_dir = scratch.path().join("intermediates");
        fs::create_dir_all(&target_root).unwrap();
        fs::create_dir_all(&intermediate_dir).unwrap();

        let hop2 = intermediate_dir.join("hop2-stopped-wsl");
        let stopped_dest = PathBuf::from(r"\\wsl.localhost\hermes-stopped\home\me\.hermes\skills\s");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&stopped_dest, &hop2).is_err() {
                junction::create(&stopped_dest, &hop2).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&stopped_dest, &hop2).unwrap();
        }

        let hop1 = target_root.join("two-hop-wsl");
        create_dir_link(&hop2, &hop1);

        let err = classify_unmanaged_entry(
            &OwnershipContext::new(&target_root),
            &UnmanagedEntryInput {
                entry_path: &hop1,
                relative_path: "two-hop-wsl",
                frontmatter_name: None,
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("currently stopped"),
            "2-hop symlink into stopped WSL must fail lexically: {err}"
        );
    }

    #[test]
    fn classifies_symlink_loop_and_file_parent_not_a_directory_as_broken_link() {
        let scratch = Scratch::new();
        let target_root = scratch.path().join("home/.claude/skills");
        let links_dir = scratch.path().join("links");
        fs::create_dir_all(&target_root).unwrap();
        fs::create_dir_all(&links_dir).unwrap();

        // 1. Symlink loop: loop-a -> loop-b -> loop-a
        let loop_a = target_root.join("loop-a");
        let loop_b = links_dir.join("loop-b");
        create_dir_link(&loop_b, &loop_a);
        create_dir_link(&loop_a, &loop_b);

        let d_loop = classify_unmanaged_entry(
            &OwnershipContext::new(&target_root),
            &UnmanagedEntryInput {
                entry_path: &loop_a,
                relative_path: "loop-a",
                frontmatter_name: None,
            },
        )
        .unwrap();
        assert!(d_loop.is_link);
        assert!(d_loop.is_dangling);
        assert_eq!(
            d_loop.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::BrokenLink,
                owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                default_disposition: UserDisposition::Inbox,
            })
        );

        // 2. Link through a regular file parent (`blocker/child` -> NotADirectory)
        let blocker_file = links_dir.join("blocker-file");
        fs::write(&blocker_file, "not a dir").unwrap();
        let bad_target = blocker_file.join("child-skill");
        let bad_link = target_root.join("file-parent-link");
        create_dir_link(&bad_target, &bad_link);

        let d_not_dir = classify_unmanaged_entry(
            &OwnershipContext::new(&target_root),
            &UnmanagedEntryInput {
                entry_path: &bad_link,
                relative_path: "file-parent-link",
                frontmatter_name: None,
            },
        )
        .unwrap();
        assert!(d_not_dir.is_link);
        assert!(d_not_dir.is_dangling);
        assert_eq!(
            d_not_dir.classification,
            Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::BrokenLink,
                owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                default_disposition: UserDisposition::Inbox,
            })
        );
    }

    #[test]
    fn flags_hindsight_copy_divergence_against_canonical_shared_copy() {
        let scratch = Scratch::new();
        let home = scratch.path().join("home");
        let shared_hindsight = home.join(".agents/skills/hindsight-coding-agent");
        let gemini_skills = home.join(".gemini/config/skills");
        let gemini_hindsight = gemini_skills.join("hindsight-coding-agent");

        create_skill_dir(&shared_hindsight, "hindsight-coding-agent");
        create_skill_dir(&gemini_hindsight, "hindsight-coding-agent");

        // Identical contents -> diverged_from_canonical == false
        let d_same = classify_unmanaged_entry(
            &OwnershipContext::new(&gemini_skills).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &gemini_hindsight,
                relative_path: "hindsight-coding-agent",
                frontmatter_name: Some("hindsight-coding-agent"),
            },
        )
        .unwrap();
        assert_eq!(
            d_same.classification.as_ref().map(|c| c.owner_hint.as_str()),
            Some(OWNER_HINT_HINDSIGHT)
        );
        assert!(!d_same.diverged_from_canonical);

        // Diverged contents (e.g. 83 KB Gemini copy vs 4.5 KB shared copy) -> true
        fs::write(
            gemini_hindsight.join("SKILL.md"),
            "---\nname: hindsight-coding-agent\ndescription: modified gemini copy\n---\n# Diverged\n",
        )
        .unwrap();
        let d_diff = classify_unmanaged_entry(
            &OwnershipContext::new(&gemini_skills).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &gemini_hindsight,
                relative_path: "hindsight-coding-agent",
                frontmatter_name: Some("hindsight-coding-agent"),
            },
        )
        .unwrap();
        assert_eq!(
            d_diff.classification.as_ref().map(|c| c.owner_hint.as_str()),
            Some(OWNER_HINT_HINDSIGHT)
        );
        assert!(d_diff.diverged_from_canonical);
    }

    #[test]
    fn r2_03_cua_intermediate_hop_classifies_by_final_destination_and_provider_case_is_volume_aware() {
        let scratch = Scratch::new();
        let home = scratch.path().join("home");
        let shared_root = home.join(".agents/skills");
        let cua_mid = home.join(".cua-driver/mid");
        let cua_real = home.join(".cua-driver/skills/real-cua");
        let dev_checkout = home.join("git/demo");

        create_skill_dir(&dev_checkout, "demo");
        create_skill_dir(&cua_real, "real-cua");

        // Intermediate hop inside `~/.cua-driver` whose final destination is `~/git/demo`:
        // `~/.agents/skills/demo -> ~/.cua-driver/mid -> ~/git/demo` MUST classify as `dev_override`.
        create_dir_link(&dev_checkout, &cua_mid);
        let shared_demo_link = shared_root.join("demo");
        create_dir_link(&cua_mid, &shared_demo_link);

        let decision = classify_unmanaged_entry(
            &OwnershipContext::new(&shared_root).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &shared_demo_link,
                relative_path: "demo",
                frontmatter_name: Some("demo"),
            },
        )
        .unwrap();
        assert_eq!(
            decision
                .classification
                .as_ref()
                .map(|c| c.owner_hint.as_str()),
            Some(OWNER_HINT_DEV_OVERRIDE),
            "intermediate ~/.cua-driver hop ending in ~/git/demo must classify as dev_override, got {decision:?}"
        );

        // Direct link whose final destination IS under `~/.cua-driver` still classifies as `cua-driver`.
        let shared_cua_link = shared_root.join("real-cua");
        create_dir_link(&cua_real, &shared_cua_link);
        let cua_decision = classify_unmanaged_entry(
            &OwnershipContext::new(&shared_root).with_effective_home(&home),
            &UnmanagedEntryInput {
                entry_path: &shared_cua_link,
                relative_path: "real-cua",
                frontmatter_name: Some("real-cua"),
            },
        )
        .unwrap();
        assert_eq!(
            cua_decision
                .classification
                .as_ref()
                .map(|c| c.owner_hint.as_str()),
            Some(OWNER_HINT_CUA_DRIVER)
        );

        // Direct volume-aware case semantics for provider root matching:
        // Case-sensitive volumes reject `.Claude/Skills/Synced` & `.Codex/Skills/.System`.
        assert!(!is_claude_synced_entry_with_case(
            "/Volumes/CaseSens/.Claude/Skills",
            "Synced/foo",
            false
        ));
        assert!(!is_codex_system_entry_with_case(
            "/Volumes/CaseSens/.Codex/Skills",
            ".System/bar",
            false
        ));
        assert!(is_claude_synced_entry_with_case(
            "/Volumes/CaseSens/.claude/skills",
            "synced/foo",
            false
        ));
        assert!(is_codex_system_entry_with_case(
            "/Volumes/CaseSens/.codex/skills",
            ".system/bar",
            false
        ));
        // Case-insensitive volumes accept mixed case.
        assert!(is_claude_synced_entry_with_case(
            r"C:\Users\alice\.Claude\Skills",
            "Synced/foo",
            true
        ));
        assert!(is_codex_system_entry_with_case(
            r"C:\Users\alice\.Codex\Skills",
            ".System/bar",
            true
        ));
    }

    #[test]
    fn r2_05_ancestor_alias_to_offline_root_refuses_with_zero_os_probes() {
        let scratch = Scratch::new();
        let offline_root = scratch.path().join("offline_root");
        let offline_child = offline_root.join("my-skill");
        create_skill_dir(&offline_child, "my-skill");

        let parent = scratch.path().join("parent");
        let alias = parent.join("alias");
        create_dir_link(&offline_root, &alias);

        let _offline = skill_identity::OfflineRootGuard::new(vec![offline_root.clone()]);
        let log_guard = skill_identity::FsAccessLogGuard::start();

        let alias_child = alias.join("my-skill");
        let err = classify_unmanaged_entry(
            &OwnershipContext::new(&alias),
            &UnmanagedEntryInput {
                entry_path: &alias_child,
                relative_path: "my-skill",
                frontmatter_name: Some("my-skill"),
            },
        )
        .expect_err("ancestor symlink into offline root must refuse without probing offline root");
        assert!(
            err.to_string().contains("Offline root"),
            "unexpected error: {err:#}"
        );

        let offline_str = offline_root.to_string_lossy();
        let probed = log_guard.snapshot();
        for p in &probed {
            let ps = p.to_string_lossy();
            assert!(
                !same_platform_path(&ps, &offline_str)
                    && strip_lexical_prefix(&ps, &offline_str).is_none(),
                "zero OS probes may touch offline_root, saw {}",
                p.display()
            );
        }
    }
}
