use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMeta {
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub disable_model_invocation: bool,
    #[serde(default)]
    pub raw_frontmatter_chars: usize,
}

fn read_named_file_exact(dir: &Path, target_name: &str) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().ok()?.is_file() {
            continue;
        }
        if entry.file_name().to_string_lossy() == target_name {
            return std::fs::read_to_string(entry.path()).ok();
        }
    }
    None
}

fn has_named_file_exact(dir: &Path, target_name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_type().map(|ft| ft.is_file()).unwrap_or(false)
            && entry.file_name().to_string_lossy() == target_name
    })
}

pub fn parse_skill_md(dir: &Path) -> SkillMeta {
    parse_skill_md_with_candidates(dir, &["SKILL.md", "skill.md"])
}

fn parse_skill_md_with_candidates(dir: &Path, candidates: &[&str]) -> SkillMeta {
    for candidate in candidates {
        if let Some(content) = read_named_file_exact(dir, candidate) {
            return parse_frontmatter(&content);
        }
    }
    SkillMeta::default()
}

fn yaml_value_as_bool(value: &serde_yaml::Value) -> Option<bool> {
    match value {
        serde_yaml::Value::Bool(flag) => Some(*flag),
        serde_yaml::Value::Number(num) => match num.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        serde_yaml::Value::String(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_disable_model_invocation(yaml: &serde_yaml::Value) -> bool {
    let explicit_disable = yaml
        .get("disable-model-invocation")
        .or_else(|| yaml.get("disable_model_invocation"))
        .and_then(yaml_value_as_bool)
        .unwrap_or(false);
    if explicit_disable {
        return true;
    }

    let top_implicit_denied = yaml
        .get("allow_implicit_invocation")
        .or_else(|| yaml.get("allow-implicit-invocation"))
        .and_then(yaml_value_as_bool)
        == Some(false);
    if top_implicit_denied {
        return true;
    }

    yaml.get("policy")
        .and_then(|policy| {
            policy
                .get("allow_implicit_invocation")
                .or_else(|| policy.get("allow-implicit-invocation"))
        })
        .and_then(yaml_value_as_bool)
        == Some(false)
}

fn extract_frontmatter_yaml(content: &str) -> Option<&str> {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut cursor = 0usize;
    let mut yaml_start: Option<usize> = None;

    while cursor < len {
        let line_start = cursor;
        let line_end = match bytes[cursor..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                cursor += rel + 1;
                line_start + rel
            }
            None => {
                cursor = len;
                len
            }
        };

        let raw_line = &text[line_start..line_end];
        let line_body = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let fence = line_body.trim_end_matches([' ', '\t']);

        match yaml_start {
            None => {
                if line_body.trim().is_empty() {
                    continue;
                }
                if fence != "---" {
                    return None;
                }
                yaml_start = Some(cursor);
            }
            Some(start) => {
                if fence == "---" || fence == "..." {
                    return Some(&text[start..line_start]);
                }
            }
        }
    }

    None
}

pub fn parse_frontmatter(content: &str) -> SkillMeta {
    let Some(yaml_str) = extract_frontmatter_yaml(content) else {
        return SkillMeta::default();
    };

    let raw_frontmatter_chars = yaml_str.chars().count();
    let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(yaml_str) else {
        return SkillMeta::default();
    };

    let name = yaml
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let description = yaml
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let disable_model_invocation = parse_disable_model_invocation(&yaml);

    SkillMeta {
        name,
        description,
        disable_model_invocation,
        raw_frontmatter_chars,
    }
}

/// Skill directory marker files used across the application.
const SKILL_DIR_MARKERS: &[&str] = &["SKILL.md", "skill.md"];

/// Check whether a directory looks like a valid skill directory
/// (contains at least one recognised marker file).
pub fn is_valid_skill_dir(dir: &Path) -> bool {
    dir.is_dir()
        && SKILL_DIR_MARKERS
            .iter()
            .any(|name| has_named_file_exact(dir, name))
}

/// Characters that are invalid in Windows file/directory names.
const WINDOWS_RESERVED: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Reserved Windows device names that cannot be used as file/directory names.
const WINDOWS_RESERVED_BASENAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    "COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³",
];

/// Whether `name` can be used as is for a directory in the library on every
/// platform: one path segment, no control or Windows-reserved character
/// (which covers both separators and `:`), no device name, no `.`/`..`, no
/// leading or trailing space and no trailing dot. Unlike
/// [`sanitize_skill_name`] this only judges; a name from outside that fails is
/// rejected rather than rewritten into some other name (#422).
pub fn is_portable_dir_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.trim() != name || name.ends_with('.') {
        return false;
    }
    if name.chars().any(|c| c.is_control() || WINDOWS_RESERVED.contains(&c)) {
        return false;
    }
    let base = name.split('.').next().unwrap_or_default().to_ascii_uppercase();
    !WINDOWS_RESERVED_BASENAMES.contains(&base.as_str())
}

/// Sanitize a skill name so it is safe to use as a single directory component
/// on all major platforms (macOS, Linux, Windows).
///
/// Security-focused with cross-platform safety:
/// - Strips path traversal (`../`) via `Path::file_name()`
/// - Rejects bare `.` and `..`
/// - Replaces control characters with `_` (preserves position for near-injectivity)
/// - Replaces Windows-reserved characters (`<>:"/\|?*`) with `_`
/// - Trims leading/trailing whitespace and dots (Windows rejects trailing dots)
///
/// Returns `None` if the result would be empty or unsafe.
pub fn sanitize_skill_name(name: &str) -> Option<String> {
    // Take only the last path component — strips any leading `../` sequences.
    let last = std::path::Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())?;

    // Reject bare `.` and `..` (file_name() returns None for `..` on most
    // platforms, but be explicit for cross-platform safety).
    if last == ".." || last == "." {
        return None;
    }

    // Replace control characters and Windows-reserved characters with `_`.
    // Using replacement instead of removal preserves character positions,
    // making the mapping nearly injective (distinct inputs → distinct outputs).
    let clean: String = last
        .chars()
        .map(|c| {
            if c.is_control() || WINDOWS_RESERVED.contains(&c) {
                '_'
            } else {
                c
            }
        })
        .collect();

    // Trim whitespace and trailing dots (Windows ignores trailing dots/spaces
    // in directory names, which would cause silent mismatches).
    let trimmed = clean.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        None
    } else {
        let reserved = trimmed
            .split('.')
            .next()
            .map(|base| base.to_ascii_uppercase())
            .map(|upper| WINDOWS_RESERVED_BASENAMES.contains(&upper.as_str()))
            .unwrap_or(false);

        if reserved {
            Some(format!("_{}", trimmed))
        } else {
            Some(trimmed.to_string())
        }
    }
}

pub fn infer_skill_name(dir: &Path) -> String {
    let meta = parse_skill_md(dir);
    if let Some(name) = meta.name {
        if let Some(sanitized) = sanitize_skill_name(&name) {
            return sanitized;
        }
    }
    dir.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown-skill".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    // ── parse_frontmatter ──

    #[test]
    fn parse_frontmatter_full() {
        let content = "---\nname: my-skill\ndescription: A great skill\n---\n# Content";
        let meta = parse_frontmatter(content);
        assert_eq!(meta.name.as_deref(), Some("my-skill"));
        assert_eq!(meta.description.as_deref(), Some("A great skill"));
    }

    #[test]
    fn parse_frontmatter_name_only() {
        let content = "---\nname: test-skill\n---\n";
        let meta = parse_frontmatter(content);
        assert_eq!(meta.name.as_deref(), Some("test-skill"));
        assert_eq!(meta.description, None);
    }

    #[test]
    fn parse_frontmatter_no_frontmatter() {
        let content = "# Just markdown\nNo frontmatter here.";
        let meta = parse_frontmatter(content);
        assert_eq!(meta.name, None);
        assert_eq!(meta.description, None);
    }

    #[test]
    fn parse_frontmatter_empty_string() {
        let meta = parse_frontmatter("");
        assert_eq!(meta.name, None);
    }

    #[test]
    fn parse_frontmatter_invalid_yaml() {
        let content = "---\n: : broken yaml\n---\n";
        let meta = parse_frontmatter(content);
        // Should not panic, just return None
        assert_eq!(meta.name, None);
    }

    #[test]
    fn parse_frontmatter_extra_fields_ignored() {
        let content = "---\nname: foo\nauthor: bar\nversion: 1.0\n---\n";
        let meta = parse_frontmatter(content);
        assert_eq!(meta.name.as_deref(), Some("foo"));
        assert!(!meta.disable_model_invocation);
        assert!(meta.raw_frontmatter_chars > 0);
    }

    #[test]
    fn parse_frontmatter_disable_model_invocation_variants() {
        let hyphen = "---\nname: hidden-a\ndisable-model-invocation: true\n---\n";
        let meta_hyphen = parse_frontmatter(hyphen);
        assert!(meta_hyphen.disable_model_invocation);
        assert_eq!(meta_hyphen.name.as_deref(), Some("hidden-a"));

        let underscore = "---\nname: hidden-b\ndisable_model_invocation: true\n---\n";
        assert!(parse_frontmatter(underscore).disable_model_invocation);

        let quoted = "---\nname: hidden-c\ndisable-model-invocation: \"  TRUE  \"\n---\n";
        assert!(parse_frontmatter(quoted).disable_model_invocation);

        let codex_top = "---\nname: hidden-d\nallow_implicit_invocation: false\n---\n";
        assert!(parse_frontmatter(codex_top).disable_model_invocation);

        let codex_policy = "---\nname: hidden-e\npolicy:\n  allow_implicit_invocation: false\n---\n";
        assert!(parse_frontmatter(codex_policy).disable_model_invocation);

        let codex_policy_quoted =
            "---\nname: hidden-f\npolicy:\n  allow_implicit_invocation: ' false '\n---\n";
        assert!(parse_frontmatter(codex_policy_quoted).disable_model_invocation);

        let enabled = "---\nname: visible\ndisable-model-invocation: false\nallow_implicit_invocation: true\n---\n";
        let meta_enabled = parse_frontmatter(enabled);
        assert!(!meta_enabled.disable_model_invocation);
        assert!(meta_enabled.raw_frontmatter_chars > 0);

        let missing = "# No frontmatter";
        let meta_missing = parse_frontmatter(missing);
        assert!(!meta_missing.disable_model_invocation);
        assert_eq!(meta_missing.raw_frontmatter_chars, 0);
    }

    #[test]
    fn parse_frontmatter_handles_inline_and_block_scalar_dashes_bom_crlf_fences_and_numeric_flags()
    {
        // (a) Quoted inline `---` followed by `disable-model-invocation: true`
        let quoted_dashes =
            "---\nname: quoted-dash\ndescription: 'first --- second'\ndisable-model-invocation: true\n---\n# Body\n";
        let meta_quoted = parse_frontmatter(quoted_dashes);
        assert_eq!(meta_quoted.name.as_deref(), Some("quoted-dash"));
        assert_eq!(meta_quoted.description.as_deref(), Some("first --- second"));
        assert!(meta_quoted.disable_model_invocation);

        // (b) Indented literal block scalar containing `---` followed by nested policy deny
        let block_scalar = "---\nname: block-dash\ndescription: |\n  alpha\n  ---\n  beta\npolicy:\n  allow_implicit_invocation: false\n---\n";
        let meta_block = parse_frontmatter(block_scalar);
        assert_eq!(meta_block.name.as_deref(), Some("block-dash"));
        assert_eq!(
            meta_block.description.as_deref(),
            Some("alpha\n---\nbeta\n")
        );
        assert!(meta_block.disable_model_invocation);

        // (c) UTF-8 BOM + CRLF frontmatter + YAML `...` closing marker
        let bom_crlf = "\u{feff}---\r\nname: bom-crlf\r\ndescription: \"bom --- crlf\"\r\ndisable-model-invocation: true\r\n...\r\n# Body\r\n";
        let meta_bom = parse_frontmatter(bom_crlf);
        assert_eq!(meta_bom.name.as_deref(), Some("bom-crlf"));
        assert_eq!(meta_bom.description.as_deref(), Some("bom --- crlf"));
        assert!(meta_bom.disable_model_invocation);

        // (d) Markdown horizontal rule `----` or `---text` is NOT frontmatter
        let four_dashes = "----\nname: not-frontmatter\ndisable-model-invocation: true\n----\n";
        assert_eq!(parse_frontmatter(four_dashes), SkillMeta::default());
        let dash_prefix = "---foo\nname: not-frontmatter\n---\n";
        assert_eq!(parse_frontmatter(dash_prefix), SkillMeta::default());

        // (e) Numeric `1` / `0` boolean equivalents
        let numeric_disable = "---\nname: num-disable\ndisable-model-invocation: 1\n---\n";
        assert!(parse_frontmatter(numeric_disable).disable_model_invocation);

        let numeric_implicit_off =
            "---\nname: num-implicit-off\npolicy:\n  allow_implicit_invocation: 0\n---\n";
        assert!(parse_frontmatter(numeric_implicit_off).disable_model_invocation);

        let numeric_enable =
            "---\nname: num-enable\ndisable-model-invocation: 0\nallow_implicit_invocation: 1\n---\n";
        assert!(!parse_frontmatter(numeric_enable).disable_model_invocation);
    }

    // ── parse_skill_md (filesystem) ──

    #[test]
    fn parse_skill_md_reads_skill_md() {
        let tmp = tempdir().unwrap();
        fs::write(
            tmp.path().join("SKILL.md"),
            "---\nname: from-skill\ndescription: desc\n---\n",
        )
        .unwrap();

        let meta = parse_skill_md(tmp.path());
        assert_eq!(meta.name.as_deref(), Some("from-skill"));
        assert_eq!(meta.description.as_deref(), Some("desc"));
    }

    #[test]
    fn parse_skill_md_reads_lowercase_skill_md() {
        let tmp = tempdir().unwrap();
        fs::write(
            tmp.path().join("skill.md"),
            "---\nname: from-lowercase\ndescription: desc\n---\n",
        )
        .unwrap();

        let meta = parse_skill_md(tmp.path());
        assert_eq!(meta.name.as_deref(), Some("from-lowercase"));
        assert_eq!(meta.description.as_deref(), Some("desc"));
    }

    #[test]
    fn parse_skill_md_ignores_claude_md() {
        let tmp = tempdir().unwrap();
        fs::write(
            tmp.path().join("CLAUDE.md"),
            "---\nname: from-claude\n---\n",
        )
        .unwrap();

        let meta = parse_skill_md(tmp.path());
        assert_eq!(meta.name, None);
    }

    #[test]
    fn parse_skill_md_prefers_skill_md_when_claude_md_is_present() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("SKILL.md"), "---\nname: from-skill\n---\n").unwrap();
        fs::write(
            tmp.path().join("CLAUDE.md"),
            "---\nname: from-claude\n---\n",
        )
        .unwrap();

        let meta = parse_skill_md(tmp.path());
        assert_eq!(meta.name.as_deref(), Some("from-skill"));
    }

    #[test]
    fn parse_skill_md_empty_dir() {
        let tmp = tempdir().unwrap();
        let meta = parse_skill_md(tmp.path());
        assert_eq!(meta.name, None);
        assert_eq!(meta.description, None);
    }

    // ── is_valid_skill_dir ──

    #[test]
    fn is_valid_skill_dir_with_skill_md() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("SKILL.md"), "content").unwrap();
        assert!(is_valid_skill_dir(tmp.path()));
    }

    #[test]
    fn is_valid_skill_dir_accepts_lowercase_skill_md() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("skill.md"), "content").unwrap();
        assert!(is_valid_skill_dir(tmp.path()));
    }

    #[test]
    fn is_valid_skill_dir_ignores_readme_only_dirs() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("README.md"), "content").unwrap();
        assert!(!is_valid_skill_dir(tmp.path()));
    }

    #[test]
    fn is_valid_skill_dir_ignores_claude_only_dirs() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("CLAUDE.md"), "content").unwrap();
        assert!(!is_valid_skill_dir(tmp.path()));
    }

    #[test]
    fn is_valid_skill_dir_empty() {
        let tmp = tempdir().unwrap();
        assert!(!is_valid_skill_dir(tmp.path()));
    }

    #[test]
    fn is_valid_skill_dir_file_not_dir() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("not-a-dir");
        fs::write(&file, "content").unwrap();
        assert!(!is_valid_skill_dir(&file));
    }

    // ── sanitize_skill_name ──

    #[test]
    fn sanitize_normal_name() {
        assert_eq!(sanitize_skill_name("my-skill"), Some("my-skill".into()));
    }

    #[test]
    fn sanitize_strips_path_traversal() {
        assert_eq!(
            sanitize_skill_name("../../../../.bashrc"),
            Some(".bashrc".into())
        );
    }

    #[test]
    fn sanitize_rejects_dotdot() {
        assert_eq!(sanitize_skill_name(".."), None);
        assert_eq!(sanitize_skill_name("."), None);
    }

    #[test]
    fn sanitize_preserves_spaces_and_unicode() {
        assert_eq!(
            sanitize_skill_name("my skill (v2)"),
            Some("my skill (v2)".into())
        );
        assert_eq!(sanitize_skill_name("技能-测试"), Some("技能-测试".into()));
    }

    #[test]
    fn sanitize_distinct_inputs_produce_distinct_outputs() {
        // "a b" and "a-b" must NOT collapse to the same name.
        let a = sanitize_skill_name("a b");
        let b = sanitize_skill_name("a-b");
        assert_ne!(a, b);
    }

    #[test]
    fn sanitize_replaces_control_chars_with_underscore() {
        // Replace rather than remove, so "a\x00b" → "a_b" not "ab"
        assert_eq!(sanitize_skill_name("a\x00b\x07c"), Some("a_b_c".into()));
    }

    #[test]
    fn sanitize_replaces_windows_reserved_chars() {
        assert_eq!(
            sanitize_skill_name("foo:bar*baz"),
            Some("foo_bar_baz".into())
        );
        assert_eq!(sanitize_skill_name("a<b>c"), Some("a_b_c".into()));
    }

    #[test]
    fn sanitize_trims_whitespace_and_trailing_dots() {
        assert_eq!(sanitize_skill_name("  foo  "), Some("foo".into()));
        assert_eq!(sanitize_skill_name("bar..."), Some("bar".into()));
    }

    #[test]
    fn sanitize_rejects_empty_after_cleaning() {
        assert_eq!(sanitize_skill_name("   "), None);
        assert_eq!(sanitize_skill_name("..."), None);
    }

    #[test]
    fn sanitize_control_only_input_produces_underscores() {
        // Control chars become `_`, not removed — so result is non-empty.
        assert_eq!(sanitize_skill_name("\x00\x01"), Some("__".into()));
    }

    #[test]
    fn sanitize_avoids_windows_reserved_device_names() {
        assert_eq!(sanitize_skill_name("CON"), Some("_CON".into()));
        assert_eq!(sanitize_skill_name("nul.txt"), Some("_nul.txt".into()));
        assert_eq!(sanitize_skill_name("Com1"), Some("_Com1".into()));
    }

    // ── infer_skill_name ──

    #[test]
    fn infer_skill_name_from_metadata() {
        let tmp = tempdir().unwrap();
        let skill_dir = tmp.path().join("directory-name");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: metadata-name\n---\n",
        )
        .unwrap();

        assert_eq!(infer_skill_name(&skill_dir), "metadata-name");
    }

    #[test]
    fn infer_skill_name_falls_back_to_dirname() {
        let tmp = tempdir().unwrap();
        let skill_dir = tmp.path().join("my-cool-skill");
        fs::create_dir_all(&skill_dir).unwrap();

        assert_eq!(infer_skill_name(&skill_dir), "my-cool-skill");
    }
}
