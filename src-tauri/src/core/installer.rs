use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::central_repo;
use super::content_hash;
use super::path_guard;
use super::skill_metadata::{self, sanitize_skill_name};
use super::sync_engine;

pub struct InstallResult {
    pub name: String,
    pub description: Option<String>,
    pub central_path: PathBuf,
    pub content_hash: String,
    /// Nothing was at `central_path` before this install put the folder there,
    /// so undoing the install may remove it (sm-69q.20).
    pub created_folder: bool,
}

enum PreparedSource {
    Directory(PathBuf),
    Archive {
        _temp_dir: tempfile::TempDir,
        skill_dir: PathBuf,
    },
}

impl PreparedSource {
    fn open(source: &Path) -> Result<Self> {
        if source.is_dir() {
            Ok(PreparedSource::Directory(source.to_path_buf()))
        } else {
            Self::from_archive(source)
        }
    }

    fn from_archive(source: &Path) -> Result<Self> {
        if !is_skill_archive_path(source) {
            let ext = source
                .extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_default();
            bail!("Unsupported archive format: {}", ext);
        }

        let temp_dir = tempfile::tempdir()?;
        extract_archive(source, temp_dir.path())?;

        // The skill an install from the archive chose, so a check or a
        // reimport of it reads that one (sm-1pg.3 A8).
        let mut found = source_skill_dirs(temp_dir.path(), temp_dir.path());
        let skill_dir = match found.len() {
            0 => temp_dir.path().to_path_buf(),
            1 => found.remove(0),
            _ => bail!("Multiple skill directories found in archive"),
        };

        Ok(PreparedSource::Archive {
            _temp_dir: temp_dir,
            skill_dir,
        })
    }

    fn skill_dir(&self) -> &Path {
        match self {
            PreparedSource::Directory(p) => p,
            PreparedSource::Archive { skill_dir, .. } => skill_dir,
        }
    }
}

pub fn install_from_local(source: &Path, name: Option<&str>) -> Result<InstallResult> {
    let prepared = PreparedSource::open(source)?;
    let skill_dir = prepared.skill_dir();

    let sanitized_name = match name {
        Some(n) if !n.is_empty() => {
            sanitize_skill_name(n).ok_or_else(|| anyhow::anyhow!("Invalid skill name: '{}'", n))?
        }
        _ => skill_metadata::infer_skill_name(skill_dir),
    };

    let skills_dir = central_repo::skills_dir();
    let dest = unique_skill_dest(&skills_dir, &sanitized_name, skill_dir)?;
    let final_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| sanitized_name.clone());

    install_skill_dir_to_destination(skill_dir, &final_name, &dest)
}

pub fn install_from_local_to_destination(
    source: &Path,
    name: Option<&str>,
    destination: &Path,
) -> Result<InstallResult> {
    let prepared = PreparedSource::open(source)?;
    let skill_dir = prepared.skill_dir();

    let skill_name = match name {
        Some(n) if !n.is_empty() => {
            sanitize_skill_name(n).ok_or_else(|| anyhow::anyhow!("Invalid skill name: '{}'", n))?
        }
        _ => skill_metadata::infer_skill_name(skill_dir),
    };
    install_skill_dir_to_destination(skill_dir, &skill_name, destination)
}

pub fn resolve_local_skill_name(source: &Path, name: Option<&str>) -> Result<String> {
    let prepared = PreparedSource::open(source)?;
    let skill_dir = prepared.skill_dir();

    Ok(match name {
        Some(n) if !n.is_empty() => {
            sanitize_skill_name(n).ok_or_else(|| anyhow::anyhow!("Invalid skill name: '{}'", n))?
        }
        _ => skill_metadata::infer_skill_name(skill_dir),
    })
}

pub fn hash_local_source(source: &Path) -> Result<String> {
    let prepared = PreparedSource::open(source)?;
    content_hash::hash_directory(prepared.skill_dir())
}

/// [`hash_local_source`] with CRLF folded to LF, for the "do these differ by
/// anything other than line endings?" tiebreaker. Goes through the same
/// [`PreparedSource`] so an archive source is answered the same way a
/// directory source is.
pub fn hash_local_source_eol_insensitive(source: &Path) -> Result<String> {
    let prepared = PreparedSource::open(source)?;
    content_hash::hash_directory_eol_insensitive(prepared.skill_dir())
}

pub fn install_from_git_dir(source: &Path, name: Option<&str>) -> Result<InstallResult> {
    install_from_local(source, name)
}

pub fn install_skill_dir_to_destination(
    source: &Path,
    name: &str,
    destination: &Path,
) -> Result<InstallResult> {
    let meta = skill_metadata::parse_skill_md(source);

    // A local skill can be a symlink back to this exact central directory
    // (for example, after restoring the database). Treat that as an already
    // installed directory: removing `destination` here would delete the data
    // that `source` resolves to before the copy starts.
    // Only when `destination` is itself a real directory: if it is a link out
    // of the library, fall through so it is replaced by a real copy.
    if source != destination {
        let source_canonical = source.canonicalize().ok();
        let destination_canonical = destination.canonicalize().ok();
        if source_canonical.is_some()
            && source_canonical == destination_canonical
            && destination
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.file_type().is_dir())
        {
            let hash = content_hash::hash_directory(destination)?;
            return Ok(InstallResult {
                name: name.to_string(),
                description: meta.description,
                central_path: destination.to_path_buf(),
                content_hash: hash,
                created_folder: false,
            });
        }
    }

    sync_engine::ensure_dst_not_inside_src(source, destination)?;
    ensure_reinstall_keeps_local_only(source, destination)?;

    // Copy and hash a staged folder beside `destination`, then move it into
    // place: a failed copy no longer leaves a partial skill, and an existing
    // folder survives one (sm-69q.20).
    let (hash, created_folder) = super::skill_placement::place_copy(destination, |staged| {
        copy_skill_dir(source, staged)?;
        content_hash::hash_directory(staged)
    })
    .with_context(|| format!("Failed to install into {:?}", destination))?;

    Ok(InstallResult {
        name: name.to_string(),
        description: meta.description,
        central_path: destination.to_path_buf(),
        content_hash: hash,
        created_folder,
    })
}

/// Stop a reinstall over a skill folder of the library when the new copy
/// would drop ignore rules of the folder that keep files out of the library
/// backup, or replace or remove such a file (sm-21g): nothing else holds
/// them. Every folder is checked, as rules above it count too (Codex #10).
/// The skill's baseline, when it has one, tells upstream's own `.gitignore`
/// files, which a new version may change, from the owner's (AGY MINOR-4).
fn ensure_reinstall_keeps_local_only(source: &Path, destination: &Path) -> Result<()> {
    use super::skill_update_merge::exposure::{self, CheckFiles};
    let is_real_dir = destination
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_dir());
    let in_library = || {
        central_repo::relative_below(destination, &central_repo::skills_dir())
            .is_some_and(|relative| !relative.as_os_str().is_empty())
    };
    if !is_real_dir || !in_library() {
        return Ok(());
    }
    let record = super::baseline::record_for_folder(destination);
    exposure::ensure_replacement_keeps_local_only(
        "Reinstall",
        destination,
        source,
        record
            .as_ref()
            .and_then(|record| record.gitignores.as_deref()),
        record
            .as_ref()
            .map(|record| record.baseline.files.as_slice()),
        CheckFiles::ReplacedOrDeleted,
    )
}

/// Whether `path` names an archive an install from a local source extracts:
/// a `.zip` or `.skill` file, whatever the case of its extension.
pub fn is_skill_archive_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip") || ext.eq_ignore_ascii_case("skill"))
}

/// Folders a source's skills are never looked for in, as the library's
/// scanner skips them.
const SKIPPED_SOURCE_DIRS: &[&str] = &[".hub", ".git", "node_modules"];

/// The skill folders at `dir`, in path order: `dir` itself when it holds a
/// SKILL.md, otherwise each folder below it that does, at any depth (skills
/// do not nest). A folder outside `root`, or a link to one, is neither
/// entered nor returned (sm-1pg.3 A9). An install from a folder or an
/// archive and a later check or reimport of the archive all choose from
/// these (A8).
pub fn source_skill_dirs(root: &Path, dir: &Path) -> Vec<PathBuf> {
    if !path_guard::is_path_safe(root, dir) {
        return Vec::new();
    }
    if skill_metadata::is_valid_skill_dir(dir) {
        return vec![dir.to_path_buf()];
    }
    let mut found = Vec::new();
    collect_source_skill_dirs(root, dir, &mut HashSet::new(), &mut found);
    found.sort();
    found
}

/// Walks `dir` for [`source_skill_dirs`]. Each folder is entered once, by
/// where it is on disk (`visited`), so a link cycle ends.
pub fn collect_source_skill_dirs(
    root: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    found: &mut Vec<PathBuf>,
) {
    let on_disk = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(on_disk) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_skipped = SKIPPED_SOURCE_DIRS.iter().any(|skipped| entry.file_name() == *skipped);
        if !path.is_dir() || is_skipped || !path_guard::is_path_safe(root, &path) {
            continue;
        }
        if skill_metadata::is_valid_skill_dir(&path) {
            found.push(path);
        } else {
            collect_source_skill_dirs(root, &path, visited, found);
        }
    }
}

/// Extract the `.zip` or `.skill` archive at `source` into `dest`, as an
/// install from it does: an entry whose path would leave `dest` is skipped.
/// The CLI chooses the one skill in what is extracted (sm-1pg.3 A8).
pub fn extract_archive(source: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(source)?;
    let mut archive = zip::ZipArchive::new(file)?;
    safe_extract(&mut archive, dest)
}

/// Extract a ZIP archive into `dest`, skipping any entry whose path would
/// escape the destination directory (Zip Slip defence).
fn safe_extract(archive: &mut zip::ZipArchive<std::fs::File>, dest: &Path) -> Result<()> {
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;

        // enclosed_name() returns None for absolute paths and entries that
        // contain `..` components, so those are silently skipped.
        let entry_path = match entry.enclosed_name() {
            Some(name) => dest.join(name),
            None => continue,
        };

        // Belt-and-suspenders: verify the resolved path stays inside dest.
        if !entry_path.starts_with(dest) {
            continue;
        }

        if entry.is_dir() {
            std::fs::create_dir_all(&entry_path)?;
        } else {
            if let Some(parent) = entry_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut outfile = std::fs::File::create(&entry_path)?;
            std::io::copy(&mut entry, &mut outfile)?;

            // Restore Unix file permissions (especially executable bits)
            // from the ZIP entry metadata.
            #[cfg(unix)]
            {
                if let Some(mode) = entry.unix_mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &entry_path,
                        std::fs::Permissions::from_mode(mode),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Return a collision-safe destination directory for an install.
///
/// Rules:
/// - Prefer `<name>` if missing.
/// - Reuse an existing directory when it clearly belongs to the same skill
///   (same metadata `name`, or legacy no-metadata `<name>` directory).
/// - Otherwise allocate `<name>-2`, `<name>-3`, ...
fn unique_skill_dest(parent: &Path, sanitized_name: &str, source: &Path) -> Result<PathBuf> {
    let source_hash = content_hash::hash_directory(source)?;

    for i in 1u32.. {
        let candidate = if i == 1 {
            parent.join(sanitized_name)
        } else {
            parent.join(format!("{}-{}", sanitized_name, i))
        };

        if !candidate.exists() {
            return Ok(candidate);
        }

        if content_hash::hash_directory(&candidate).ok().as_deref() == Some(source_hash.as_str()) {
            return Ok(candidate);
        }
    }

    Ok(parent.join(sanitized_name))
}

fn copy_skill_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if name_str == ".git" || name_str == ".DS_Store" {
            continue;
        }

        // Skip symlinks to prevent exfiltration of files outside the skill directory
        if ft.is_symlink() {
            continue;
        }

        let dest_path = dst.join(&name);
        if ft.is_dir() {
            copy_skill_dir(&entry.path(), &dest_path)?;
        } else {
            std::fs::copy(entry.path(), &dest_path)?;
            super::fail_points::crash("install.after_file_copy");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;

    fn make_skill_dir(parent: &Path, dir_name: &str, meta_name: Option<&str>) -> PathBuf {
        let dir = parent.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(name) = meta_name {
            std::fs::write(dir.join("SKILL.md"), format!("---\nname: {}\n---\n", name)).unwrap();
        }
        dir
    }

    #[test]
    fn unique_dest_returns_base_when_free() {
        let tmp = tempdir().unwrap();
        let source = make_skill_dir(tmp.path(), "source", Some("a-b"));
        let dest = unique_skill_dest(tmp.path(), "a-b", &source).unwrap();
        assert_eq!(dest, tmp.path().join("a-b"));
    }

    #[test]
    fn unique_dest_reuses_base_for_same_content() {
        let tmp = tempdir().unwrap();
        let existing = make_skill_dir(tmp.path(), "a-b", Some("A B"));
        let source = make_skill_dir(tmp.path(), "source", Some("A B"));
        std::fs::write(existing.join("body.md"), "same").unwrap();
        std::fs::write(source.join("body.md"), "same").unwrap();

        let dest = unique_skill_dest(tmp.path(), "a-b", &source).unwrap();
        assert_eq!(dest, tmp.path().join("a-b"));
    }

    #[test]
    fn unique_dest_uses_suffix_for_different_content_even_if_name_matches() {
        let tmp = tempdir().unwrap();
        let existing = make_skill_dir(tmp.path(), "a-b", Some("A-B"));
        let source = make_skill_dir(tmp.path(), "source", Some("A-B"));
        std::fs::write(existing.join("body.md"), "old").unwrap();
        std::fs::write(source.join("body.md"), "new").unwrap();

        let dest = unique_skill_dest(tmp.path(), "a-b", &source).unwrap();
        assert_eq!(dest, tmp.path().join("a-b-2"));
    }

    #[test]
    fn unique_dest_reuses_existing_suffix_for_same_content() {
        let tmp = tempdir().unwrap();
        let first = make_skill_dir(tmp.path(), "a-b", Some("A-B"));
        let second = make_skill_dir(tmp.path(), "a-b-2", Some("A-B"));
        let source = make_skill_dir(tmp.path(), "source", Some("A-B"));
        std::fs::write(first.join("body.md"), "first").unwrap();
        std::fs::write(second.join("body.md"), "second").unwrap();
        std::fs::write(source.join("body.md"), "second").unwrap();

        let dest = unique_skill_dest(tmp.path(), "a-b", &source).unwrap();
        assert_eq!(dest, tmp.path().join("a-b-2"));
    }

    #[test]
    fn install_skill_dir_refuses_destination_inside_source() {
        let tmp = tempdir().unwrap();
        let source = make_skill_dir(tmp.path(), "skills", Some("skills"));
        std::fs::write(source.join("body.md"), "data").unwrap();
        let destination = source.join("skills");

        let err = install_skill_dir_to_destination(&source, "skills", &destination)
            .err()
            .expect("expected refusal");
        assert!(
            err.to_string().contains("infinite recursion"),
            "unexpected error: {err}"
        );
        // The source must not be touched, and no nested copy must exist.
        assert!(source.join("body.md").exists());
        assert!(!destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn central_skill_symlink_import_preserves_content() {
        let tmp = tempdir().unwrap();
        let destination = make_skill_dir(tmp.path(), "central", Some("central"));
        std::fs::write(destination.join("only-copy.txt"), "precious").unwrap();
        let source = tmp.path().join("agent-link");
        std::os::unix::fs::symlink(&destination, &source).unwrap();
        let expected_hash = content_hash::hash_directory(&destination).unwrap();
        assert_eq!(
            unique_skill_dest(tmp.path(), "central", &source).unwrap(),
            destination
        );

        let result = install_skill_dir_to_destination(&source, "central", &destination);
        assert_eq!(
            std::fs::read_to_string(destination.join("only-copy.txt")).unwrap(),
            "precious"
        );
        let result = result.expect("reimporting a link to the central skill should succeed");
        assert_eq!(result.content_hash, expected_hash);
        assert_eq!(result.central_path, destination);
    }

    #[cfg(unix)]
    #[test]
    fn central_destination_symlink_is_materialized_as_directory() {
        let tmp = tempdir().unwrap();
        let source = make_skill_dir(tmp.path(), "external", Some("external"));
        std::fs::write(source.join("only-copy.txt"), "precious").unwrap();
        let destination = tmp.path().join("central-link");
        std::os::unix::fs::symlink(&source, &destination).unwrap();

        install_skill_dir_to_destination(&source, "external", &destination).unwrap();
        assert!(
            destination.symlink_metadata().unwrap().file_type().is_dir(),
            "the central library must own a real directory"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("only-copy.txt")).unwrap(),
            "precious"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join("only-copy.txt")).unwrap(),
            "precious"
        );
    }

    #[test]
    fn unique_dest_legacy_no_metadata_base_can_reinstall_if_content_matches() {
        let tmp = tempdir().unwrap();
        let existing = make_skill_dir(tmp.path(), "legacy", None);
        let source = make_skill_dir(tmp.path(), "source", None);
        std::fs::write(existing.join("body.md"), "same").unwrap();
        std::fs::write(source.join("body.md"), "same").unwrap();

        let dest = unique_skill_dest(tmp.path(), "legacy", &source).unwrap();
        assert_eq!(dest, tmp.path().join("legacy"));
    }

    /// An archive source is prepared by the same extraction, so the tiebreaker
    /// has to answer for it exactly as it does for a directory: a CRLF archive
    /// of the same skill is not an update. Covers the only source shape where
    /// the comparison re-extracts rather than re-walking.
    #[test]
    fn eol_insensitive_hash_sees_through_an_archive_with_crlf_content() {
        let tmp = tempdir().unwrap();
        let archive = tmp.path().join("demo.skill");
        write_skill_archive(&archive, "line one\r\nline two\r\n");

        let extracted = tmp.path().join("extracted");
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(extracted.join("SKILL.md"), "---\nname: Demo Skill\n---\n").unwrap();
        std::fs::write(extracted.join("body.md"), "line one\nline two\n").unwrap();

        assert_ne!(
            hash_local_source(&archive).unwrap(),
            content_hash::hash_directory(&extracted).unwrap(),
            "the byte hashes disagree, which is what sends the check to the tiebreaker"
        );
        assert_eq!(
            hash_local_source_eol_insensitive(&archive).unwrap(),
            content_hash::hash_directory_eol_insensitive(&extracted).unwrap()
        );
    }

    fn write_skill_archive(path: &Path, body: &str) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        zip.start_file("demo-skill/SKILL.md", options).unwrap();
        zip.write_all(b"---\nname: Demo Skill\n---\n").unwrap();
        zip.start_file("demo-skill/body.md", options).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn hash_local_source_matches_extracted_archive_representation() {
        let tmp = tempdir().unwrap();
        let archive = tmp.path().join("demo.skill");
        write_skill_archive(&archive, "same content");

        let extracted = tmp.path().join("extracted");
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(extracted.join("SKILL.md"), "---\nname: Demo Skill\n---\n").unwrap();
        std::fs::write(extracted.join("body.md"), "same content").unwrap();

        let archive_hash = hash_local_source(&archive).unwrap();
        let dir_hash = content_hash::hash_directory(&extracted).unwrap();

        assert_eq!(archive_hash, dir_hash);
    }

    #[test]
    fn hash_local_source_detects_archive_content_changes() {
        let tmp = tempdir().unwrap();
        let archive = tmp.path().join("demo.zip");
        write_skill_archive(&archive, "v1");
        let first_hash = hash_local_source(&archive).unwrap();

        write_skill_archive(&archive, "v2");
        let second_hash = hash_local_source(&archive).unwrap();

        assert_ne!(first_hash, second_hash);
    }
}
