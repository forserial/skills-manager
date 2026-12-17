use serde::Serialize;
use std::collections::{HashMap, HashSet};

use super::{
    error::AppError,
    skill_store::SkillStore,
    tool_adapters::{self, CustomToolDef, ToolCategory},
};

#[derive(Debug, Clone, Serialize)]
pub struct ToolInfo {
    pub key: String,
    pub display_name: String,
    pub installed: bool,
    pub skills_dir: String,
    pub enabled: bool,
    pub is_custom: bool,
    pub has_path_override: bool,
    pub project_relative_skills_dir: Option<String>,
    pub has_project_path_override: bool,
    pub category: ToolCategory,
    /// Icon key for custom agents (see `CustomToolDef::icon`). `None` for
    /// built-in tools, which are keyed by `key` instead.
    pub icon: Option<String>,
}

pub fn get_disabled_tools(store: &SkillStore) -> Vec<String> {
    store
        .get_setting("disabled_tools")
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
        .unwrap_or_default()
}

/// Default ordering for the agent list, roughly most- to least-known.
///
/// The settings page groups agents by whether they were detected on this
/// machine, so this order is what a user sees while scanning the *undetected*
/// list looking for something to install — which makes "how likely is this to
/// be the one they mean" the only useful sort key.
///
/// Ranked 2026-08-07 from GitHub stars for the open-source agents (openclaw
/// 385k, hermes 227k, opencode 194k, claude-code 141k, gemini-cli 106k, codex
/// 104k, openhands 83k, cline 66k, goose 52k, continue 35k, then a 24–27k
/// cluster: deepagents, crush, qwen-code, kilocode, roo-code) and from market
/// position for the closed-source ones (Copilot ~42% share / 20M+ users,
/// Cursor $2B ARR / 1M+ paying seats, Windsurf the third major editor).
///
/// The two units are not directly comparable, so the head blends them rather
/// than pretending stars rank a product with no public repo. Stars also
/// overstate the general-purpose assistants — openclaw and hermes draw
/// stargazers far beyond the people who code with them daily — so they sit
/// below the agents this app most often syncs skills to, not at the very top
/// their raw counts would buy.
///
/// Agents past the end of this list fall through in adapter-registration
/// order. Re-measure before editing; do not reorder on impressions.
const DEFAULT_PRIORITY_ORDER: &[&str] = &[
    "claude_code",
    "codex",
    "cursor",
    "github_copilot",
    "gemini_cli",
    "opencode",
    "openclaw",
    "hermes",
    "openhands",
    "cline",
    "goose",
    "windsurf",
    "continue",
    "grok",
    "antigravity",
    "qwen_code",
    "crush",
    "kilo_code",
    "roo_code",
    "deepagents",
    "amp",
    "kiro",
    "omp_agent",
];

pub fn get_tool_order(store: &SkillStore) -> Vec<String> {
    store
        .get_setting("tool_order")
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
        .unwrap_or_default()
}

pub fn set_tool_order(store: &SkillStore, order: &[String]) -> Result<(), AppError> {
    let json = serde_json::to_string(order)
        .map_err(|e| AppError::internal(format!("Failed to serialize: {e}")))?;
    store.set_setting("tool_order", &json).map_err(AppError::db)
}

/// Merge a saved tool order with the actual list of available tool keys.
/// - Keeps saved entries in their saved order (filtering out keys that no longer exist).
/// - If saved is empty, seeds with the built-in default priority list.
/// - Slots a newly-registered priority agent into its canonical position
///   (right after the previous priority agent already present) so e.g. a new
///   built-in `grok` lands next to `codex` even for users who already have a
///   saved order, instead of being dumped at the bottom.
/// - Appends any remaining keys (non-priority new agents) at the end in their
///   natural adapter order.
fn merge_order(saved: &[String], all_keys: &[String]) -> Vec<String> {
    let all_set: HashSet<&str> = all_keys.iter().map(|s| s.as_str()).collect();
    let mut out: Vec<String> = Vec::with_capacity(all_keys.len());

    for k in saved {
        if all_set.contains(k.as_str()) && !out.iter().any(|x| x == k) {
            out.push(k.clone());
        }
    }

    if out.is_empty() {
        for k in DEFAULT_PRIORITY_ORDER {
            if all_set.contains(*k) {
                out.push((*k).to_string());
            }
        }
    }

    let mut anchor: Option<usize> = None;
    for key in DEFAULT_PRIORITY_ORDER {
        if !all_set.contains(*key) {
            continue;
        }
        match out.iter().position(|x| x == key) {
            Some(idx) => anchor = Some(idx),
            None => {
                let insert_at = anchor.map_or(0, |a| a + 1);
                out.insert(insert_at, (*key).to_string());
                anchor = Some(insert_at);
            }
        }
    }

    for k in all_keys {
        if !out.iter().any(|x| x == k) {
            out.push(k.clone());
        }
    }

    out
}

pub fn disabled_tools_set(store: &SkillStore) -> HashSet<String> {
    get_disabled_tools(store).into_iter().collect()
}

pub fn set_disabled_tools(store: &SkillStore, disabled: &[String]) -> Result<(), AppError> {
    let json = serde_json::to_string(disabled)
        .map_err(|e| AppError::internal(format!("Failed to serialize: {e}")))?;
    store
        .set_setting("disabled_tools", &json)
        .map_err(AppError::db)
}

pub fn get_custom_tool_paths(store: &SkillStore) -> HashMap<String, String> {
    tool_adapters::custom_tool_paths(store)
}

pub fn set_custom_tool_paths(
    store: &SkillStore,
    paths: &HashMap<String, String>,
) -> Result<(), AppError> {
    let json = serde_json::to_string(paths)
        .map_err(|e| AppError::internal(format!("Failed to serialize: {e}")))?;
    store
        .set_setting("custom_tool_paths", &json)
        .map_err(AppError::db)
}

pub fn get_custom_tool_project_paths(store: &SkillStore) -> HashMap<String, String> {
    tool_adapters::custom_tool_project_paths(store)
}

pub fn set_custom_tool_project_paths(
    store: &SkillStore,
    paths: &HashMap<String, String>,
) -> Result<(), AppError> {
    let json = serde_json::to_string(paths)
        .map_err(|e| AppError::internal(format!("Failed to serialize: {e}")))?;
    store
        .set_setting("custom_tool_project_paths", &json)
        .map_err(AppError::db)
}

pub fn get_custom_tools(store: &SkillStore) -> Vec<CustomToolDef> {
    tool_adapters::custom_tools(store)
}

pub fn set_custom_tools(store: &SkillStore, custom_tools: &[CustomToolDef]) -> Result<(), AppError> {
    let json = serde_json::to_string(custom_tools)
        .map_err(|e| AppError::internal(format!("Failed to serialize: {e}")))?;
    store
        .set_setting("custom_tools", &json)
        .map_err(AppError::db)
}

/// Change the custom agent definitions as one write
/// ([`SkillStore::update_setting`]), so two edits never start from the same
/// list and an edit cannot bring back an agent removed after it read the list
/// (sm-1pg.4). `change` runs with the database locked: it must only edit the
/// list. When it fails, or leaves the list as it was, nothing is written.
///
/// A stored list that does not parse fails the change instead of being
/// replaced. Reading treats such a list as no agents
/// ([`tool_adapters::custom_tools`]), so writing over it would drop every
/// definition it holds.
pub fn update_custom_tools<T>(
    store: &SkillStore,
    change: impl FnOnce(&mut Vec<CustomToolDef>) -> Result<T, AppError>,
) -> Result<T, AppError> {
    store
        .update_setting("custom_tools", |stored| {
            let saved = parse_stored_custom_tools(stored.as_deref())?;
            let mut custom_tools = saved.clone();
            let outcome = change(&mut custom_tools)?;
            if custom_tools == saved {
                return Ok((None, outcome));
            }
            let json = serde_json::to_string(&custom_tools)
                .map_err(|e| AppError::internal(format!("Failed to serialize: {e}")))?;
            Ok((Some(json), outcome))
        })
        .map_err(AppError::db)?
}

fn parse_stored_custom_tools(stored: Option<&str>) -> Result<Vec<CustomToolDef>, AppError> {
    match stored {
        Some(json) if !json.trim().is_empty() => serde_json::from_str(json).map_err(|e| {
            AppError::internal(format!(
                "The saved custom agents cannot be read, so they were left unchanged: {e}"
            ))
        }),
        _ => Ok(Vec::new()),
    }
}

pub fn set_custom_tool_icon(
    store: &SkillStore,
    key: &str,
    icon: Option<String>,
) -> Result<(), AppError> {
    update_custom_tools(store, |customs| {
        let tool = customs
            .iter_mut()
            .find(|ct| ct.key == key)
            .ok_or_else(|| AppError::not_found(format!("Unknown custom agent: {key}")))?;
        tool.icon = icon;
        Ok(())
    })
}

pub fn normalize_skills_dir_input(path: &str) -> Result<String, AppError> {
    let raw = path.trim();
    if raw.is_empty() {
        return Err(AppError::invalid_input("Path is required"));
    }

    let expanded = if raw == "~" {
        dirs::home_dir()
            .ok_or_else(|| AppError::internal("Cannot determine home directory"))?
            .to_string_lossy()
            .to_string()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        dirs::home_dir()
            .ok_or_else(|| AppError::internal("Cannot determine home directory"))?
            .join(rest)
            .to_string_lossy()
            .to_string()
    } else if !std::path::Path::new(raw).is_absolute() {
        return Err(AppError::invalid_input(
            "Skills path must be absolute (or start with ~/)",
        ));
    } else {
        raw.to_string()
    };

    Ok(expanded)
}

pub fn normalize_project_relative_skills_dir_input(path: &str) -> Result<Option<String>, AppError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let candidate = std::path::Path::new(trimmed);
    if candidate.is_absolute() {
        return Err(AppError::invalid_input(
            "Project skills path must be relative to the project root",
        ));
    }
    if candidate
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(AppError::invalid_input(
            "Project skills path cannot contain parent directory segments",
        ));
    }
    Ok(Some(trimmed.trim_matches('/').to_string()))
}

pub fn list_tool_info(store: &SkillStore) -> Vec<ToolInfo> {
    let disabled = disabled_tools_set(store);
    let project_overrides = get_custom_tool_project_paths(store);
    let custom_icons: HashMap<String, Option<String>> = get_custom_tools(store)
        .into_iter()
        .map(|ct| (ct.key, ct.icon))
        .collect();
    let infos: Vec<ToolInfo> = tool_adapters::all_tool_adapters(store)
        .into_iter()
        .map(|adapter| ToolInfo {
            key: adapter.key.clone(),
            display_name: adapter.display_name.clone(),
            installed: adapter.is_installed(),
            skills_dir: adapter.skills_dir().to_string_lossy().to_string(),
            enabled: !disabled.contains(&adapter.key),
            is_custom: adapter.is_custom,
            has_path_override: adapter.has_path_override(),
            project_relative_skills_dir: {
                let project_dir = adapter.project_relative_skills_dir();
                if project_dir.is_empty() {
                    None
                } else {
                    Some(project_dir.to_string())
                }
            },
            // Only built-in adapters have a default project path to reset back to;
            // custom tools clear their path instead of resetting.
            has_project_path_override: !adapter.is_custom
                && project_overrides.contains_key(&adapter.key),
            category: adapter.category,
            icon: custom_icons.get(&adapter.key).cloned().flatten(),
        })
        .collect();

    let saved = get_tool_order(store);
    let all_keys: Vec<String> = infos.iter().map(|i| i.key.clone()).collect();
    let ordered_keys = merge_order(&saved, &all_keys);

    let mut by_key: HashMap<String, ToolInfo> = infos.into_iter().map(|i| (i.key.clone(), i)).collect();
    ordered_keys
        .into_iter()
        .filter_map(|k| by_key.remove(&k))
        .collect()
}

/// Keys older versions saved: `clawdbot` is now `openclaw`, and a custom
/// agent keyed `omp_agent` gave way to the built-in agent of that key.
const LEGACY_OPENCLAW_KEY: &str = "clawdbot";
const OPENCLAW_KEY: &str = "openclaw";
const LEGACY_OMP_KEY: &str = "omp_agent";

pub fn migrate_legacy_tool_keys(store: &SkillStore) -> Result<(), AppError> {
    let mut changed = false;

    let mut disabled = get_disabled_tools(store);
    if disabled.iter().any(|k| k == LEGACY_OPENCLAW_KEY) {
        for key in &mut disabled {
            if key == LEGACY_OPENCLAW_KEY {
                *key = OPENCLAW_KEY.to_string();
            }
        }
        disabled.sort();
        disabled.dedup();
        set_disabled_tools(store, &disabled)?;
        changed = true;
    }

    let mut custom_paths = get_custom_tool_paths(store);
    let mut custom_paths_changed = false;
    if let Some(old_path) = custom_paths.remove(LEGACY_OPENCLAW_KEY) {
        custom_paths.entry(OPENCLAW_KEY.to_string()).or_insert(old_path);
        custom_paths_changed = true;
        changed = true;
    }

    let mut custom_project_paths = get_custom_tool_project_paths(store);
    let mut custom_project_paths_changed = false;

    // Decide from the list as read now, but migrate the list as it stands
    // when it is written, so an agent another instance changed or removed
    // meanwhile stays as that instance left it (sm-1pg.4).
    let saved_custom_tools = get_custom_tools(store);
    let mut migrated_custom_tools = saved_custom_tools.clone();
    let legacy = migrate_custom_tool_list(&mut migrated_custom_tools);
    let custom_tools_need_migrating = migrated_custom_tools != saved_custom_tools;
    if legacy.renamed_or_removed {
        changed = true;
    }
    if let Some(skills_dir) = legacy.omp_skills_dir {
        if !custom_paths.contains_key(LEGACY_OMP_KEY) {
            custom_paths.insert(LEGACY_OMP_KEY.to_string(), skills_dir);
            custom_paths_changed = true;
        }
    }
    if let Some(project_path) = legacy.omp_project_path {
        if !custom_project_paths.contains_key(LEGACY_OMP_KEY) {
            custom_project_paths.insert(LEGACY_OMP_KEY.to_string(), project_path);
            custom_project_paths_changed = true;
        }
    }

    for value in custom_paths.values_mut() {
        if let Ok(normalized) = normalize_skills_dir_input(value) {
            if *value != normalized {
                *value = normalized;
                custom_paths_changed = true;
                changed = true;
            }
        }
    }

    // The custom `omp_agent` folders are saved for the built-in agent before
    // the entry they come from is removed, so a migration cut off in between
    // finds the entry again on the next start.
    if custom_paths_changed {
        set_custom_tool_paths(store, &custom_paths)?;
    }
    if custom_project_paths_changed {
        set_custom_tool_project_paths(store, &custom_project_paths)?;
        changed = true;
    }
    if custom_tools_need_migrating {
        update_custom_tools(store, |custom_tools| {
            migrate_custom_tool_list(custom_tools);
            Ok(())
        })?;
    }

    if changed || store.has_tool_key_references(LEGACY_OPENCLAW_KEY).map_err(AppError::db)? {
        store
            .remap_tool_key_references(LEGACY_OPENCLAW_KEY, OPENCLAW_KEY)
            .map_err(AppError::db)?;
    }
    if changed {
        log::info!("Migrated legacy tool settings");
    }
    Ok(())
}

/// What [`migrate_custom_tool_list`] found in a custom agent list.
#[derive(Default)]
struct LegacyCustomTools {
    /// A legacy entry was removed or renamed.
    renamed_or_removed: bool,
    /// The folders of a removed custom `omp_agent`, which become the
    /// built-in agent's overrides.
    omp_skills_dir: Option<String>,
    omp_project_path: Option<String>,
}

/// Migrate a custom agent list in memory: remove custom `omp_agent` entries,
/// rename `clawdbot` to `openclaw` (dropping it when an `openclaw` entry
/// exists), and normalize every skills folder. It reads no files, so it can
/// run inside [`update_custom_tools`].
fn migrate_custom_tool_list(custom_tools: &mut Vec<CustomToolDef>) -> LegacyCustomTools {
    let mut legacy = LegacyCustomTools::default();

    let count_before = custom_tools.len();
    custom_tools.retain(|custom| {
        if custom.key != LEGACY_OMP_KEY {
            return true;
        }
        if legacy.omp_skills_dir.is_none() {
            legacy.omp_skills_dir = Some(custom.skills_dir.clone());
        }
        if legacy.omp_project_path.is_none() {
            legacy.omp_project_path = custom.project_relative_skills_dir.clone();
        }
        false
    });
    legacy.renamed_or_removed = custom_tools.len() != count_before;

    if custom_tools.iter().any(|c| c.key == LEGACY_OPENCLAW_KEY) {
        let has_new = custom_tools.iter().any(|c| c.key == OPENCLAW_KEY);
        let mut migrated = Vec::with_capacity(custom_tools.len());
        let mut seen_keys = HashSet::new();
        for mut custom in std::mem::take(custom_tools) {
            if custom.key == LEGACY_OPENCLAW_KEY {
                if has_new {
                    continue;
                }
                custom.key = OPENCLAW_KEY.to_string();
            }
            if seen_keys.insert(custom.key.clone()) {
                migrated.push(custom);
            }
        }
        *custom_tools = migrated;
        legacy.renamed_or_removed = true;
    }

    for custom in custom_tools.iter_mut() {
        if let Ok(normalized) = normalize_skills_dir_input(&custom.skills_dir) {
            custom.skills_dir = normalized;
        }
    }

    legacy
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;
    use std::time::Duration;
    use tempfile::tempdir;


    fn v(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn fresh_install_uses_default_priority_order() {
        let all = v(&[
            "cursor",
            "claude_code",
            "omp_agent",
            "codex",
            "grok",
            "gemini_cli",
            "opencode",
        ]);
        let order = merge_order(&[], &all);
        // Priority list comes first, then remaining adapters in their natural order.
        assert_eq!(order[0], "claude_code");
        assert_eq!(order[1], "codex");
        assert_eq!(order[2], "cursor");
        // omp_agent is last in the priority list, so it sits behind every other
        // ranked agent rather than near the top.
        let opencode = order.iter().position(|k| k == "opencode").unwrap();
        let omp = order.iter().position(|k| k == "omp_agent").unwrap();
        assert!(omp > opencode);
    }

    #[test]
    fn unranked_agents_follow_the_ranked_ones() {
        // `pochi` is not in DEFAULT_PRIORITY_ORDER, so it falls through to the
        // tail even though the adapter list happens to mention it first.
        let all = v(&["pochi", "claude_code", "cline"]);
        let order = merge_order(&[], &all);
        assert_eq!(order, v(&["claude_code", "cline", "pochi"]));
    }

    #[test]
    fn new_priority_agent_slots_after_its_predecessor() {
        // Existing user whose saved order predates `cursor`, the agent ranked
        // immediately after `codex`.
        let saved = v(&["claude_code", "codex", "gemini_cli", "opencode"]);
        let all = v(&["claude_code", "codex", "cursor", "gemini_cli", "opencode"]);
        let order = merge_order(&saved, &all);
        let codex = order.iter().position(|k| k == "codex").unwrap();
        assert_eq!(order[codex + 1], "cursor", "cursor must land right after codex");
        // Existing entries keep their relative order.
        assert!(
            order.iter().position(|k| k == "gemini_cli").unwrap()
                < order.iter().position(|k| k == "opencode").unwrap()
        );
    }

    #[test]
    fn new_agent_anchors_to_its_ranked_predecessor_within_the_saved_order() {
        // A saved order the user has rearranged, so the ranked predecessor sits
        // somewhere other than where DEFAULT_PRIORITY_ORDER would put it.
        let saved = v(&["claude_code", "codex", "grok", "gemini_cli", "cursor", "opencode"]);
        let all = v(&[
            "cursor",
            "claude_code",
            "omp_agent",
            "codex",
            "grok",
            "gemini_cli",
            "opencode",
        ]);
        let order = merge_order(&saved, &all);
        let grok = order.iter().position(|k| k == "grok").unwrap();
        let omp_agent = order.iter().position(|k| k == "omp_agent").unwrap();
        let claude_code = order.iter().position(|k| k == "claude_code").unwrap();
        // omp_agent is last in DEFAULT_PRIORITY_ORDER, so its anchor is grok —
        // the last ranked agent ahead of it that this user has — and it lands
        // wherever *the user* put grok. That is deliberately not "after every
        // mainstream agent": gemini_cli, cursor and opencode follow grok in
        // this saved order, so omp_agent precedes them. The guarantee under
        // test is the anchoring, not an absolute position.
        assert_eq!(order[grok + 1], "omp_agent");
        assert!(
            omp_agent > claude_code + 1,
            "omp_agent must not sit right after claude_code"
        );
    }

    #[test]
    fn non_priority_new_agent_appends_at_end() {
        let saved = v(&["claude_code", "codex"]);
        let all = v(&["claude_code", "codex", "some_new_tool"]);
        let order = merge_order(&saved, &all);
        assert_eq!(order.last().unwrap(), "some_new_tool");
    }
    #[test]
    fn migrates_custom_omp_agent_to_builtin_overrides() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        let legacy_skills = tmp.path().join("legacy-skills");
        let explicit_skills = tmp.path().join("explicit-skills");

        set_custom_tools(
            &store,
            &[
                CustomToolDef {
                    key: "omp_agent".to_string(),
                    display_name: "Legacy Custom OMP".to_string(),
                    skills_dir: legacy_skills.to_string_lossy().into_owned(),
                    project_relative_skills_dir: Some(".legacy/skills".to_string()),
                    category: ToolCategory::Lobster,
                    icon: None,
                },
                CustomToolDef {
                    key: "custom_agent".to_string(),
                    display_name: "Custom Agent".to_string(),
                    skills_dir: tmp.path().join("custom-skills").to_string_lossy().into_owned(),
                    project_relative_skills_dir: Some(".custom/skills".to_string()),
                    category: ToolCategory::Lobster,
                    icon: None,
                },
            ],
        )
        .unwrap();

        migrate_legacy_tool_keys(&store).unwrap();

        let customs = get_custom_tools(&store);
        assert!(!customs.iter().any(|custom| custom.key == "omp_agent"));
        assert!(customs.iter().any(|custom| custom.key == "custom_agent"));

        let custom_paths = get_custom_tool_paths(&store);
        assert_eq!(custom_paths.get("omp_agent"), Some(&legacy_skills.to_string_lossy().into_owned()));

        let project_paths = get_custom_tool_project_paths(&store);
        assert_eq!(project_paths.get("omp_agent"), Some(&".legacy/skills".to_string()));

        set_custom_tools(
            &store,
            &[CustomToolDef {
                key: "omp_agent".to_string(),
                display_name: "Legacy Custom OMP".to_string(),
                skills_dir: legacy_skills.to_string_lossy().into_owned(),
                project_relative_skills_dir: Some(".legacy/skills".to_string()),
                category: ToolCategory::Lobster,
                icon: None,
            }],
        )
        .unwrap();
        set_custom_tool_paths(
            &store,
            &HashMap::from([(
                "omp_agent".to_string(),
                explicit_skills.to_string_lossy().into_owned(),
            )]),
        )
        .unwrap();
        set_custom_tool_project_paths(
            &store,
            &HashMap::from([(
                "omp_agent".to_string(),
                ".explicit/skills".to_string(),
            )]),
        )
        .unwrap();

        migrate_legacy_tool_keys(&store).unwrap();

        let customs = get_custom_tools(&store);
        assert!(!customs.iter().any(|custom| custom.key == "omp_agent"));

        let custom_paths = get_custom_tool_paths(&store);
        assert_eq!(custom_paths.get("omp_agent"), Some(&explicit_skills.to_string_lossy().into_owned()));

        let project_paths = get_custom_tool_project_paths(&store);
        assert_eq!(project_paths.get("omp_agent"), Some(&".explicit/skills".to_string()));
    }

    /// `set_custom_tool_icon` rewrites the whole `custom_tools` setting, so it
    /// must carry every other field and agent through unchanged.
    #[test]
    fn setting_a_custom_agent_icon_changes_only_that_icon() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        let custom_agent = |key: &str| CustomToolDef {
            key: key.to_string(),
            display_name: format!("Agent {key}"),
            skills_dir: format!("/agents/{key}/skills"),
            project_relative_skills_dir: Some(format!(".{key}/skills")),
            category: ToolCategory::Lobster,
            icon: None,
        };
        set_custom_tools(&store, &[custom_agent("first"), custom_agent("second")]).unwrap();
        let icons_by_agent = |store: &SkillStore| -> Vec<(String, Option<String>)> {
            get_custom_tools(store)
                .into_iter()
                .map(|custom| (custom.key, custom.icon))
                .collect()
        };

        set_custom_tool_icon(&store, "second", Some("cursor".to_string())).unwrap();

        assert_eq!(
            icons_by_agent(&store),
            vec![
                ("first".to_string(), None),
                ("second".to_string(), Some("cursor".to_string())),
            ]
        );
        let second = &get_custom_tools(&store)[1];
        assert_eq!(second.display_name, "Agent second");
        assert_eq!(second.skills_dir, "/agents/second/skills");
        assert_eq!(second.project_relative_skills_dir.as_deref(), Some(".second/skills"));
        assert_eq!(second.category, ToolCategory::Lobster);

        set_custom_tool_icon(&store, "second", None).unwrap();
        assert_eq!(get_custom_tools(&store)[1].icon, None);

        let unknown = set_custom_tool_icon(&store, "missing", Some("cursor".to_string()))
            .unwrap_err();
        assert_eq!(unknown.kind, crate::core::error::ErrorKind::NotFound);
        assert_eq!(
            icons_by_agent(&store),
            vec![("first".to_string(), None), ("second".to_string(), None)]
        );
    }

    /// A stored list that does not parse reads as no agents, so a change must
    /// fail instead of writing a list without them (sm-1pg.4).
    #[test]
    fn an_unreadable_custom_agent_list_is_not_written_over() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        let unreadable = r#"[{"key":"cut_off","display_name":"#;
        store.set_setting("custom_tools", unreadable).unwrap();

        let refused = set_custom_tool_icon(&store, "cut_off", Some("cursor".to_string()))
            .unwrap_err();

        assert_eq!(refused.kind, crate::core::error::ErrorKind::Internal);
        assert_eq!(
            store.get_setting("custom_tools").unwrap().as_deref(),
            Some(unreadable)
        );
    }

    /// Two instances can start from the same legacy list. The second one's
    /// migration reads that list while the first is changing it, and must
    /// then migrate the list the first left, not write back the one it read
    /// (sm-1pg.4).
    #[test]
    fn a_migration_that_read_an_older_list_keeps_another_connections_changes() {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("skills.db");
        let custom_agent = |key: &str| CustomToolDef {
            key: key.to_string(),
            display_name: key.to_string(),
            skills_dir: tmp.path().join(key).to_string_lossy().into_owned(),
            project_relative_skills_dir: None,
            category: ToolCategory::Coding,
            icon: None,
        };
        let first = SkillStore::new(&db).unwrap();
        set_custom_tools(
            &first,
            &[custom_agent("omp_agent"), custom_agent("agent_a"), custom_agent("agent_b")],
        )
        .unwrap();
        let second = SkillStore::new(&db).unwrap();
        let first_has_read = Barrier::new(2);

        thread::scope(|scope| {
            scope.spawn(|| {
                // The first instance migrates the list, removes `agent_a` and
                // gives `agent_b` an icon, in one write.
                update_custom_tools(&first, |customs| {
                    first_has_read.wait();
                    // Hold the write while the second instance reads the list.
                    thread::sleep(Duration::from_millis(200));
                    customs.retain(|c| c.key != "omp_agent" && c.key != "agent_a");
                    let agent_b = customs.iter_mut().find(|c| c.key == "agent_b").unwrap();
                    agent_b.icon = Some("cursor".to_string());
                    Ok(())
                })
                .unwrap();
            });
            first_has_read.wait();
            migrate_legacy_tool_keys(&second).unwrap();
        });

        let icons_by_agent: Vec<(String, Option<String>)> = get_custom_tools(&first)
            .into_iter()
            .map(|custom| (custom.key, custom.icon))
            .collect();
        assert_eq!(
            icons_by_agent,
            vec![("agent_b".to_string(), Some("cursor".to_string()))]
        );
        assert_eq!(
            get_custom_tool_paths(&first).get("omp_agent"),
            Some(&custom_agent("omp_agent").skills_dir)
        );
    }
}
