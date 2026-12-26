use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;

use crate::prompts::{agent_system_prompt, AgentPrompt};
use crate::tools::files::resolve_within;

const SKILLS_DIR: &str = ".echelon/skills";
const LLD_ENTRY: &str = "lld";
const TERMINOLOGY_FILE: &str = ".echelon/terminology.md";

#[derive(Deserialize)]
struct SkillFrontmatter {
    #[serde(default)]
    name: String,
    description: String,
    #[serde(default)]
    agents: Vec<String>,
}

pub fn system_prompt(agent: &AgentPrompt, role: &str, project_root: &Path) -> String {
    let skills_dir = project_root.join(SKILLS_DIR);
    let mut text = String::from(agent.system_prompt);
    for name in &agent.frontmatter.skills {
        match read_skill(&skills_dir, name) {
            Some(body) => text.push_str(&format!("\n\n<skill name=\"{name}\">\n{}\n</skill>", body.trim())),
            None => eprintln!("ERROR: pre-loaded skill '{name}' of {role} could not be read"),
        }
    }
    let available = available_skills(&skills_dir, role, &agent.frontmatter.skills);
    if !available.is_empty() {
        text.push_str("\n\n");
        text.push_str(&available);
    }
    text
}

pub fn task_prompt(prompt: Arc<str>, summaries: &str, files: &[String], lld: &str, project_root: &Path) -> Arc<str> {
    let mut text = String::from(&*prompt);
    if let Ok(content) = std::fs::read_to_string(project_root.join(TERMINOLOGY_FILE)) {
        if !content.trim().is_empty() {
            text.push_str(&format!("\n\n## {TERMINOLOGY_FILE}\n\n{}", content.trim_end()));
        }
    }
    if !summaries.is_empty() {
        text.push_str("\n\n");
        text.push_str(summaries.trim_end());
    }
    for entry in files {
        let path = if entry == LLD_ENTRY { lld } else { entry };
        if path.is_empty() {
            continue;
        }
        let Ok(full) = resolve_within(project_root, path) else { continue };
        let Ok(content) = std::fs::read_to_string(full) else { continue };
        text.push_str(&format!("\n\n## {path}\n\n{}", content.trim_end()));
    }
    if text.len() == prompt.len() {
        prompt
    } else {
        Arc::from(text)
    }
}

pub fn validate_skills(project_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(project_root.join(SKILLS_DIR)) else { return Vec::new() };
    let mut problems = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(text) = std::fs::read_to_string(entry.path().join("SKILL.md")) else {
            problems.push(format!("{name}: SKILL.md is missing or unreadable"));
            continue;
        };
        let Some((frontmatter, body)) = split_frontmatter(&text) else {
            problems.push(format!("{name}: SKILL.md has no frontmatter"));
            continue;
        };
        let skill: SkillFrontmatter = match serde_yaml::from_str(frontmatter) {
            Ok(skill) => skill,
            Err(e) => {
                problems.push(format!("{name}: the frontmatter is invalid ({e})"));
                continue;
            }
        };
        if skill.name != name {
            problems.push(format!("{name}: name must equal the folder name, found '{}'", skill.name));
        }
        if skill.description.trim().is_empty() {
            problems.push(format!("{name}: the description is empty"));
        }
        for agent in &skill.agents {
            if agent_system_prompt(agent).is_none() {
                problems.push(format!("{name}: unknown agent '{agent}' in agents"));
            }
        }
        if body.trim().is_empty() {
            problems.push(format!("{name}: the skill body is empty"));
        }
    }
    problems.sort();
    problems
}

fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    text.strip_prefix("---\n")?.split_once("\n---\n")
}

fn read_skill(skills_dir: &Path, name: &str) -> Option<String> {
    if name.is_empty() || name.contains(['/', '\\']) || name.contains("..") {
        return None;
    }
    let text = std::fs::read_to_string(skills_dir.join(name).join("SKILL.md")).ok()?;
    match split_frontmatter(&text) {
        Some((_, body)) => Some(body.to_string()),
        None => Some(text),
    }
}

fn available_skills(skills_dir: &Path, role: &str, pre_loaded: &[String]) -> String {
    let Ok(entries) = std::fs::read_dir(skills_dir) else { return String::new() };
    let mut skills: Vec<(String, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if pre_loaded.contains(&name) {
                return None;
            }
            let text = std::fs::read_to_string(entry.path().join("SKILL.md")).ok()?;
            let (frontmatter, _) = split_frontmatter(&text)?;
            let skill: SkillFrontmatter = serde_yaml::from_str(frontmatter).ok()?;
            (skill.agents.is_empty() || skill.agents.iter().any(|agent| agent == role)).then(|| (name, skill.description))
        })
        .collect();
    if skills.is_empty() {
        return String::new();
    }
    skills.sort();
    let mut text = String::from("<available_skills>");
    for (name, description) in skills {
        text.push_str(&format!("\n<skill><name>{name}</name><description>{description}</description></skill>"));
    }
    text.push_str("\n</available_skills>");
    text
}