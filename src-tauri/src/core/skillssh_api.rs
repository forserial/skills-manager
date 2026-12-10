use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use super::{error::AppError, skill_metadata::is_portable_dir_name, well_known::SiteRef};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillsShSkill {
    pub id: String,
    pub skill_id: String,
    pub skills_sh_url: String,
    pub name: String,
    pub source: String,
    pub installs: u64,
}

pub fn validate_install_id(skill_id: &str) -> Result<(), AppError> {
    if skill_id.trim().is_empty() {
        return Err(AppError::invalid_input("Skill id is empty"));
    }
    if !is_portable_dir_name(skill_id) {
        return Err(AppError::invalid_input(format!("Invalid skill id: '{skill_id}'")));
    }
    Ok(())
}

pub fn encoded_repo_path(source: &str) -> Result<String, AppError> {
    let (owner, repo) = source.split_once('/').unwrap_or_default();
    if [owner, repo].iter().any(|s| s.is_empty() || matches!(*s, "." | "..") || s.contains(['/', '\\'])) {
        return Err(AppError::invalid_input("Expected a skills.sh owner/repo source"));
    }
    Ok(format!("{}/{}", urlencoding::encode(owner), urlencoding::encode(repo)))
}

pub fn marketplace_url(source: &str, skill_id: &str) -> Result<String, AppError> {
    if source.contains('/') {
        validate_install_id(skill_id)?;
        let repo = encoded_repo_path(source)?;
        Ok(format!("https://skills.sh/{repo}/{}", urlencoding::encode(skill_id)))
    } else {
        Ok(SiteRef::from_parts(source, skill_id)?.canonical_url())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum LeaderboardType {
    AllTime,
    Trending,
    Hot,
}

impl LeaderboardType {
    pub fn from_str(s: &str) -> Self {
        match s {
            "trending" => Self::Trending,
            "hot" => Self::Hot,
            _ => Self::AllTime,
        }
    }

    fn url(&self) -> &str {
        match self {
            Self::AllTime => "https://skills.sh/",
            Self::Trending => "https://skills.sh/trending",
            Self::Hot => "https://skills.sh/hot",
        }
    }
}

pub fn build_http_client(proxy_url: Option<&str>, timeout_secs: u64) -> reqwest::blocking::Client {
    let mut builder = reqwest::blocking::Client::builder()
        .user_agent("skills-manager")
        .timeout(std::time::Duration::from_secs(timeout_secs));
    if let Some(proxy) = proxy_url.filter(|s| !s.is_empty()) {
        if let Ok(p) = reqwest::Proxy::all(proxy) {
            builder = builder.proxy(p);
        }
    }
    builder.build().unwrap_or_default()
}

pub fn fetch_leaderboard(
    board: LeaderboardType,
    proxy_url: Option<&str>,
) -> Result<Vec<SkillsShSkill>> {
    let client = build_http_client(proxy_url, 15);

    let html = client
        .get(board.url())
        .send()
        .context("Failed to fetch skills.sh")?
        .text()
        .context("Failed to read response")?;

    parse_leaderboard_html(&html)
}

fn parse_leaderboard_html(html: &str) -> Result<Vec<SkillsShSkill>> {
    if let Ok(skills) = parse_next_data(html) {
        if !skills.is_empty() {
            return Ok(skills);
        }
    }

    let skills = parse_embedded_skill_objects(html)?;
    if skills.is_empty() {
        log::warn!("Could not find skills in skills.sh HTML");
    }
    Ok(skills)
}

fn parse_next_data(html: &str) -> Result<Vec<SkillsShSkill>> {
    let marker = r#"<script id="__NEXT_DATA__" type="application/json">"#;
    let start = html
        .find(marker)
        .ok_or_else(|| anyhow::anyhow!("__NEXT_DATA__ not found"))?
        + marker.len();

    let end = html[start..]
        .find("</script>")
        .ok_or_else(|| anyhow::anyhow!("Closing script tag not found"))?
        + start;

    let json_str = &html[start..end];
    let data: serde_json::Value =
        serde_json::from_str(json_str).context("Failed to parse __NEXT_DATA__ JSON")?;

    let skills_array = data
        .pointer("/props/pageProps/initialSkills")
        .or_else(|| data.pointer("/props/pageProps/skills"))
        .or_else(|| data.pointer("/props/pageProps/items"))
        .and_then(|v| v.as_array());

    match skills_array {
        Some(arr) => Ok(parse_skills_array(arr)),
        None => Ok(Vec::new()),
    }
}

fn parse_skills_array(arr: &[serde_json::Value]) -> Vec<SkillsShSkill> {
    let mut seen = HashSet::new();
    let mut skills = Vec::new();

    for item in arr {
        let source = item
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let skill_id = item
            .get("skillId")
            .or_else(|| item.get("skill_id"))
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let Ok(skills_sh_url) = marketplace_url(&source, &skill_id) else {
            continue;
        };

        let id = format!("{}/{}", source, skill_id);
        if !seen.insert(id.clone()) {
            continue;
        }

        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .unwrap_or(&skill_id)
            .to_string();
        let installs = item.get("installs").and_then(|v| v.as_u64()).unwrap_or(0);

        skills.push(SkillsShSkill {
            id,
            skills_sh_url,
            skill_id,
            name,
            source,
            installs,
        });
    }

    skills
}

fn parse_embedded_skill_objects(html: &str) -> Result<Vec<SkillsShSkill>> {
    let pattern = Regex::new(
        r#"(?:\\)?\"source(?:\\)?\":(?:\\)?\"(?P<source>[^"\\]+)(?:\\)?\",(?:[^{}]|\\.)*?(?:(?:\\)?\"skillId(?:\\)?\"|(?:\\)?\"skill_id(?:\\)?\"):(?:\\)?\"(?P<skill_id>[^"\\]+)(?:\\)?\",(?:[^{}]|\\.)*?(?:\\)?\"name(?:\\)?\":(?:\\)?\"(?P<name>[^"\\]*)(?:\\)?\",(?:[^{}]|\\.)*?(?:\\)?\"installs(?:\\)?\":(?P<installs>\d+)"#,
    )
    .context("Failed to build skills.sh regex")?;

    let fallback_pattern = Regex::new(
        r#"\{"source":"(?P<source>[^"]+)","skill_id":"(?P<skill_id>[^"]+)"(?:,"name":"(?P<name>[^"]*)")?(?:.*?"installs":(?P<installs>\d+))?\}"#,
    )
    .context("Failed to build fallback skills.sh regex")?;

    let mut skills = parse_embedded_with_regex(html, &pattern);
    if skills.is_empty() {
        skills = parse_embedded_with_regex(html, &fallback_pattern);
    }

    Ok(skills)
}

fn parse_embedded_with_regex(html: &str, pattern: &Regex) -> Vec<SkillsShSkill> {
    let mut seen = HashSet::new();
    let mut skills = Vec::new();

    for caps in pattern.captures_iter(html) {
        let source = match caps.name("source") {
            Some(v) => v.as_str().replace(r#"\""#, "\""),
            None => continue,
        };
        let skill_id = match caps.name("skill_id") {
            Some(v) => v.as_str().replace(r#"\""#, "\""),
            None => continue,
        };
        let Ok(skills_sh_url) = marketplace_url(&source, &skill_id) else {
            continue;
        };

        let id = format!("{}/{}", source, skill_id);
        if !seen.insert(id.clone()) {
            continue;
        }

        let name = caps
            .name("name")
            .map(|v| v.as_str().replace(r#"\""#, "\""))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| skill_id.clone());
        let installs = caps
            .name("installs")
            .and_then(|v| v.as_str().parse::<u64>().ok())
            .unwrap_or(0);

        skills.push(SkillsShSkill {
            id,
            skills_sh_url,
            skill_id,
            name,
            source,
            installs,
        });
    }

    skills
}

pub fn search_skills(
    query: &str,
    limit: usize,
    proxy_url: Option<&str>,
) -> Result<Vec<SkillsShSkill>> {
    let client = build_http_client(proxy_url, 15);

    let url = format!(
        "https://skills.sh/api/search?q={}&limit={}",
        urlencoding::encode(query),
        limit
    );

    let resp: serde_json::Value = client
        .get(&url)
        .send()
        .context("Failed to search skills.sh")?
        .json()
        .context("Failed to parse search response")?;

    if let Some(arr) = resp.as_array() {
        return Ok(parse_skills_array(arr));
    }

    let skills_array = resp.get("skills").and_then(|v| v.as_array());
    match skills_array {
        Some(arr) => Ok(parse_skills_array(arr)),
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_embedded_skill_objects, parse_next_data};

    #[test]
    fn marketplace_results_use_raw_ids_and_one_encoded_segment() {
        let id = "技能 #50%2F@";
        let items = serde_json::json!([
            {"source": "o/r", "skillId": "trim "},
            {"source": "o/r", "skillId": id},
            {"source": "example.org", "skillId": id}
        ]);
        let skills = super::parse_skills_array(items.as_array().unwrap());
        assert_eq!(skills.len(), 2);
        let encoded = "%E6%8A%80%E8%83%BD%20%2350%252F%40";
        assert_eq!(skills[0].skills_sh_url, format!("https://skills.sh/o/r/{encoded}"));
        assert_eq!(skills[1].skills_sh_url, format!("https://skills.sh/site/example.org/{encoded}"));
        let site = crate::core::well_known::parse_site_ref(&skills[1].skills_sh_url).unwrap();
        assert_eq!(site.skill_name, id);
        assert_eq!(site.canonical_url(), skills[1].skills_sh_url);
    }

    #[test]
    fn parses_legacy_next_data_payload() {
        let html = r#"
        <html>
          <script id="__NEXT_DATA__" type="application/json">
            {"props":{"pageProps":{"initialSkills":[{"source":"antfu/skills","skillId":"vite","name":"vite","installs":152}]}}}
          </script>
        </html>
        "#;

        let skills = parse_next_data(html).expect("legacy payload should parse");
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].id, "antfu/skills/vite");
    }

    #[test]
    fn parses_current_rsc_payload() {
        let html = r#"
        <script>self.__next_f.push([1,"...\n[{\"source\":\"anthropics/skills\",\"skillId\":\"template-skill\",\"name\":\"template-skill\",\"installs\":238},{\"source\":\"vercel/ai\",\"skillId\":\"ai-sdk\",\"name\":\"ai-sdk\",\"installs\":265}]...\n"])</script>
        "#;

        let skills = parse_embedded_skill_objects(html).expect("rsc payload should parse");
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].id, "anthropics/skills/template-skill");
        assert_eq!(skills[1].id, "vercel/ai/ai-sdk");
    }

    #[test]
    fn parses_legacy_embedded_payload() {
        let html = r#"
        {"source":"openai/skills","skill_id":"playwright","name":"playwright","installs":2}
        "#;

        let skills = parse_embedded_skill_objects(html).expect("legacy fallback should parse");
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].id, "openai/skills/playwright");
    }
}
