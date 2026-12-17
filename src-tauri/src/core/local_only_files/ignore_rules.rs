//! Ignore rules laid out apart from the library, for Git to match.
//!
//! Git's own `.gitignore` files decide what a backup leaves out, and only Git
//! matches them exactly: folder rules, `!` negations, a folder that keeps its
//! files out whatever a later rule says. To ask what rules that are not on
//! disk yet would match, this module writes them into a throwaway repository,
//! each at its path in the library, and asks `git check-ignore` there. The
//! files asked about get empty folders for their parents and nothing else, so
//! no byte of them leaves the library.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use tempfile::TempDir;

use super::{git_path_bytes, git_path_text, native, output_with_input};
use crate::core::git_backup::STANDARD_IGNORES;
use crate::core::git_command::git_command;

pub(super) struct IgnoreRules {
    dir: TempDir,
    /// `-c` settings that make Git match names as it does in the library.
    settings: Vec<String>,
}

impl IgnoreRules {
    /// A repository with no rules written in yet, which matches names as the
    /// library does and takes the library's `.git/info/exclude` and the
    /// user's `core.excludesFile`.
    pub(super) fn new(skills_dir: &Path) -> Result<Self> {
        let mut rules = Self::without_rules(skills_dir)?;
        if let Ok(exclude) = std::fs::read(skills_dir.join(".git/info/exclude")) {
            rules.write(".git/info/exclude", &exclude)?;
        }
        if let Some(file) = library_setting(skills_dir, "core.excludesFile", true)? {
            // Git reads a relative path from the library's top folder, which
            // the repository here is not.
            let file = skills_dir.join(file);
            rules.settings.push(format!("core.excludesFile={}", file.display()));
        }
        Ok(rules)
    }

    /// A repository with the app's standard ignore lines at its root and no
    /// other rule, the user's own neither: what makes a file disposable
    /// (sm-wm7).
    pub(super) fn standard(skills_dir: &Path) -> Result<Self> {
        let mut rules = Self::without_rules(skills_dir)?;
        rules.write(".git/info/exclude", b"")?;
        let no_rules = rules.dir.path().join(".git/no-rules");
        rules.write(".git/no-rules", b"")?;
        rules.settings.push(format!("core.excludesFile={}", no_rules.display()));
        rules.write(".gitignore", format!("{}\n", STANDARD_IGNORES.join("\n")).as_bytes())?;
        Ok(rules)
    }

    fn without_rules(skills_dir: &Path) -> Result<Self> {
        let dir = tempfile::tempdir().context("failed to create a folder for ignore rules")?;
        let initialized = git_command()
            .args(["init", "-q"])
            .arg(dir.path())
            .output()
            .context("failed to run git")?;
        if !initialized.status.success() {
            bail!("git init failed: {}", String::from_utf8_lossy(&initialized.stderr).trim());
        }

        let mut settings = Vec::new();
        for name in ["core.ignorecase", "core.precomposeunicode"] {
            settings.push(format!("{name}={}", library_setting(skills_dir, name, false)?
                .unwrap_or_else(|| "false".to_string())));
        }
        Ok(Self { dir, settings })
    }

    /// Writes `rules` as the ignore file at `path` in the library.
    pub(super) fn write(&self, path: &str, rules: &[u8]) -> Result<()> {
        let file = native(self.dir.path(), path).with_context(|| format!("cannot lay out {path} here"))?;
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&file, rules).with_context(|| format!("failed to lay out {path}"))
    }

    /// The paths of `files`, in the form of [`git_path_text`], that the rules
    /// keep out of a commit. A rule for folders only matches a parent folder,
    /// never one of the files. A file this system has no name for is never
    /// matched.
    pub(super) fn ignored(&self, files: &[String]) -> Result<HashSet<String>> {
        let mut listing = Vec::new();
        for file in files {
            let Some(laid_out) = native(self.dir.path(), file) else { continue };
            if let Some(parent) = laid_out.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to lay out the folders of {file}"))?;
            }
            listing.extend(git_path_bytes(file));
            listing.push(0);
        }
        if listing.is_empty() {
            return Ok(HashSet::new());
        }

        let mut command = git_command();
        for setting in &self.settings {
            command.args(["-c", setting]);
        }
        command.arg("-C").arg(self.dir.path()).args(["check-ignore", "--no-index", "-z", "--stdin"]);
        let output = output_with_input(&mut command, &listing)?;
        // 1: none of them is ignored.
        if !matches!(output.status.code(), Some(0 | 1)) {
            bail!("git check-ignore failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(git_path_text)
            .collect())
    }
}

/// The library's value for the setting `name`, as Git reads it there.
fn library_setting(skills_dir: &Path, name: &str, is_path: bool) -> Result<Option<String>> {
    let mut command = git_command();
    command.arg("-C").arg(skills_dir).arg("config");
    if is_path {
        command.arg("--path");
    }
    let output = command.args(["--get", name]).output().context("failed to run git")?;
    match output.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&output.stdout).trim().to_string())),
        // 1: the setting is not set.
        Some(1) => Ok(None),
        _ => bail!("git config failed: {}", String::from_utf8_lossy(&output.stderr).trim()),
    }
}
