//! Deterministic ownership classifier for unmanaged skill entries on disk
//! (`B-8`, `A-5`, `A-6`).
//!
//! Shared by Sync Inbox scanning (`commands/inbox.rs`) and Effective Load
//! evaluation (`core/effective_load.rs`). Strictly read-only and never wakes
//! stopped WSL distributions: all WSL UNC paths are checked lexically before
//! any filesystem syscall.

use anyhow::Result;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::central_repo;
use super::hermes_profiles::{self, BundledManifest, HubLockIndex};
use super::sync_engine::{self, EntryKind};
use super::target_registry::{
    effective_home_dir, normalize_platform_dir_key, normalize_relative_path, same_platform_path,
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
/// `entry_path`, or a symlink's destination points into a stopped WSL distro.
pub fn classify_unmanaged_entry(
    ctx: &OwnershipContext<'_>,
    input: &UnmanagedEntryInput<'_>,
) -> Result<OwnershipDecision> {
    let target_root_str = ctx.target_root.to_string_lossy();
    let entry_path_str = input.entry_path.to_string_lossy();
    hermes_profiles::ensure_wsl_path_running(&target_root_str)?;
    hermes_profiles::ensure_wsl_path_running(&entry_path_str)?;

    let norm_rel = normalize_relative_path(input.relative_path);
    let slug = entry_slug(&norm_rel, input.entry_path);

    let entry_kind = sync_engine::entry_kind(input.entry_path)?;
    let is_link = matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction);

    let mut link_target: Option<String> = None;
    let mut resolved_link_path: Option<PathBuf> = None;

    if is_link {
        let raw_target = std::fs::read_link(input.entry_path)?;
        let clean_raw = clean_link_target_display(&raw_target);
        // Never dereference a link pointing into a stopped WSL distribution.
        hermes_profiles::ensure_wsl_path_running(&clean_raw)?;

        let candidate_path = resolve_link_path(input.entry_path, &raw_target);
        hermes_profiles::ensure_wsl_path_running(&candidate_path.to_string_lossy())?;

        match std::fs::metadata(input.entry_path) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(OwnershipDecision {
                    classification: Some(ClassifiedOwnership {
                        ownership_class: OwnershipClass::BrokenLink,
                        owner_hint: OWNER_HINT_BROKEN_LINK.to_string(),
                        default_disposition: UserDisposition::Inbox,
                    }),
                    link_target: Some(clean_raw),
                    is_link: true,
                    is_dangling: true,
                });
            }
            Err(err) => return Err(err.into()),
            Ok(_) => {
                let resolved = dunce::canonicalize(input.entry_path).unwrap_or(candidate_path);
                link_target = Some(clean_link_target_display(&resolved));
                resolved_link_path = Some(resolved);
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
        return Ok(OwnershipDecision {
            classification: None,
            link_target,
            is_link,
            is_dangling: false,
        });
    }

    // 1. Hermes `.bundled_manifest` (real directories only).
    if !is_link {
        if let Some(manifest) = ctx.bundled_manifest {
            if let Some(origin_hash) = manifest.lookup(input.frontmatter_name, &slug) {
                let untouched = origin_hash
                    .is_some_and(|h| hermes_profiles::hermes_matches_origin_hash(input.entry_path, h));
                let (ownership_class, default_disposition) = if untouched {
                    (OwnershipClass::VendorBundled, UserDisposition::ExternalOwned)
                } else {
                    (OwnershipClass::VendorBundledEdited, UserDisposition::Inbox)
                };
                return Ok(OwnershipDecision {
                    classification: Some(ClassifiedOwnership {
                        ownership_class,
                        owner_hint: OWNER_HINT_HERMES_BUNDLED.to_string(),
                        default_disposition,
                    }),
                    link_target,
                    is_link,
                    is_dangling: false,
                });
            }
        }
    }

    // 2. Hermes `.hub/lock.json`.
    if let Some(hub_lock) = ctx.hub_lock {
        if hub_lock.is_hub_installed(&norm_rel, input.frontmatter_name, &slug) {
            return Ok(OwnershipDecision {
                classification: Some(ClassifiedOwnership {
                    ownership_class: OwnershipClass::ThirdParty,
                    owner_hint: OWNER_HINT_HERMES_HUB.to_string(),
                    default_disposition: UserDisposition::ExternalOwned,
                }),
                link_target,
                is_link,
                is_dangling: false,
            });
        }
    }

    // 3. Codex `.system/` bundled skills.
    if is_codex_system_entry(&target_root_str, &norm_rel) {
        return Ok(OwnershipDecision {
            classification: Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::VendorBundled,
                owner_hint: OWNER_HINT_CODEX_SYSTEM.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            is_dangling: false,
        });
    }

    // 4. Claude `synced/` managed bundles.
    if is_claude_synced_entry(&target_root_str, &norm_rel) {
        return Ok(OwnershipDecision {
            classification: Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_CLAUDE_SYNCED.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            is_dangling: false,
        });
    }

    // 5. Orca skills (in `~/.agents/skills`, or links into `~/.agents/skills/{orca-*,orchestration}`
    //    or Orca program resources).
    if is_orca_entry(
        &slug,
        &target_root_str,
        resolved_link_path.as_deref(),
        effective_home,
    ) {
        return Ok(OwnershipDecision {
            classification: Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_ORCA.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            is_dangling: false,
        });
    }

    // 6. Hindsight coding-agent skills (real directory or link).
    if is_hindsight_entry(&slug, input.frontmatter_name) {
        return Ok(OwnershipDecision {
            classification: Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_HINDSIGHT.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            is_dangling: false,
        });
    }

    // 7. cua-driver (by slug or link destination under `<home>/.cua-driver`).
    if is_cua_driver_entry(&slug, resolved_link_path.as_deref(), effective_home) {
        return Ok(OwnershipDecision {
            classification: Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_CUA_DRIVER.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link,
            is_dangling: false,
        });
    }

    // 8. Remaining external symlinks/junctions pointing outside the central library.
    if is_link {
        return Ok(OwnershipDecision {
            classification: Some(ClassifiedOwnership {
                ownership_class: OwnershipClass::ThirdParty,
                owner_hint: OWNER_HINT_DEV_OVERRIDE.to_string(),
                default_disposition: UserDisposition::ExternalOwned,
            }),
            link_target,
            is_link: true,
            is_dangling: false,
        });
    }

    // 9. Fallback: let caller run `LibraryIndex` content classification.
    Ok(OwnershipDecision {
        classification: None,
        link_target,
        is_link: false,
        is_dangling: false,
    })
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

fn resolve_link_path(link_path: &Path, raw_target: &Path) -> PathBuf {
    let cleaned = PathBuf::from(clean_link_target_display(raw_target));
    if cleaned.is_absolute() {
        cleaned
    } else if let Some(parent) = link_path.parent() {
        parent.join(cleaned)
    } else {
        cleaned
    }
}

fn is_path_inside_dir(candidate: &Path, dir: &Path) -> bool {
    let dir_canonical = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let cand_str = candidate.to_string_lossy();
    let dir_str = dir.to_string_lossy();
    let dir_canon_str = dir_canonical.to_string_lossy();

    same_platform_path(&cand_str, &dir_str)
        || same_platform_path(&cand_str, &dir_canon_str)
        || strip_lexical_prefix(&cand_str, &dir_str).is_some()
        || strip_lexical_prefix(&cand_str, &dir_canon_str).is_some()
}

fn normalized_segments(path_str: &str) -> Vec<String> {
    normalize_platform_dir_key(path_str)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn path_contains_contiguous_segments(path_str: &str, needle: &[&str]) -> bool {
    let segs = normalized_segments(path_str);
    segs.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle)
            .all(|(actual, expected)| actual == expected)
    })
}

fn path_ends_with_segments(path_str: &str, suffix: &[&str]) -> bool {
    let segs = normalized_segments(path_str);
    if segs.len() < suffix.len() {
        return false;
    }
    segs[segs.len() - suffix.len()..]
        .iter()
        .zip(suffix)
        .all(|(actual, expected)| actual == expected)
}

fn first_rel_segment(norm_rel: &str) -> &str {
    norm_rel.split('/').next().unwrap_or("")
}

fn is_codex_system_entry(target_root_str: &str, norm_rel: &str) -> bool {
    first_rel_segment(norm_rel).eq_ignore_ascii_case(".system")
        || path_ends_with_segments(target_root_str, &[".codex", "skills", ".system"])
        || path_contains_contiguous_segments(target_root_str, &[".codex", "skills", ".system"])
}

fn is_claude_synced_entry(target_root_str: &str, norm_rel: &str) -> bool {
    first_rel_segment(norm_rel).eq_ignore_ascii_case("synced")
        || path_contains_contiguous_segments(target_root_str, &[".claude", "skills", "synced"])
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
            let shared_canon =
                dunce::canonicalize(shared_dir).unwrap_or_else(|_| shared_dir.clone());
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
            let shared_canon =
                dunce::canonicalize(shared_dir).unwrap_or_else(|_| shared_dir.clone());
            let rel_under_shared = strip_lexical_prefix(&resolved_str, &shared_dir.to_string_lossy())
                .or_else(|| strip_lexical_prefix(&resolved_str, &shared_canon.to_string_lossy()));
            if let Some(rel) = rel_under_shared {
                let norm_rel = normalize_relative_path(&rel);
                let top = first_rel_segment(&norm_rel);
                if is_orca_target_name(top) {
                    return true;
                }
            }
        }

        if path_contains_contiguous_segments(&resolved_str, &["orca", "resources"])
            || path_contains_contiguous_segments(&resolved_str, &["orca.app", "contents", "resources"])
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

fn is_cua_driver_entry(
    slug: &str,
    resolved_link_path: Option<&Path>,
    effective_home: Option<&Path>,
) -> bool {
    if slug.eq_ignore_ascii_case("cua-driver") {
        return true;
    }
    if let (Some(resolved), Some(home)) = (resolved_link_path, effective_home) {
        let cua_root = home.join(".cua-driver");
        if is_path_inside_dir(resolved, &cua_root) {
            return true;
        }
    }
    false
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

    #[test]
    fn refuses_stopped_wsl_paths_lexically_without_touching_disk() {
        let _scratch = Scratch::new();
        hermes_profiles::set_test_running_wsl_distros(Some(vec!["openclaw".to_string()]));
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
        hermes_profiles::set_test_running_wsl_distros(None);

        assert!(
            err.to_string().contains("currently stopped"),
            "unexpected error: {err}"
        );
    }
}
