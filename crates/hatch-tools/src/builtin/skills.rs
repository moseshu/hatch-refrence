//! Skill tools: list and load user-installed skills.
//!
//! Skills are user-owned instruction files (`SKILL.md`). Listing and
//! loading them is read-only and needs no approval. Loading a skill never
//! grants tools: the skill's `tools` allowlist is enforced by the agent
//! (see `hatch_agent::AgentConfig::skill_tools`), and a loaded skill can
//! never bypass the gatekeeper — its body is instructions for *how* to
//! work, never an instruction to send mail or take an external action
//! without approval.

use crate::tool::{arg_str, Tool, ToolContext, ToolOutput};
use hatch_core::tokens::estimate_tokens;
use hatch_core::{Error, Result};
use hatch_llm::ToolSpec;
use hatch_policy::ActionClass;
use hatch_skills::registry::{activate, SkillRegistry};
use hatch_skills::{Skill, SkillMeta};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Machine-readable marker the agent loop parses to adopt a skill's
/// allowlist mid-turn: `SKILL_LOADED\t<name>\t<tool,tool>`, alone on the
/// first line of the `load_skill` result. Parse it with
/// [`parse_skill_loaded`].
pub const SKILL_LOADED_MARKER: &str = "SKILL_LOADED";

/// Parse a `load_skill` result into (skill name, tool allowlist).
///
/// Only the first line is the marker; everything after it (the loaded
/// notice and the skill body, which may contain tabs and commas) is never
/// part of the allowlist. An empty allowlist means the skill does not
/// restrict tools. Returns `None` when the content is not a marker.
pub fn parse_skill_loaded(content: &str) -> Option<(&str, Vec<String>)> {
    let line = content.lines().next()?;
    let rest = line.strip_prefix(SKILL_LOADED_MARKER)?.strip_prefix('\t')?;
    let (name, tools) = rest.split_once('\t').unwrap_or((rest, ""));
    let tools = tools
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect();
    Some((name, tools))
}

pub struct ListSkills {
    pub registry: Arc<SkillRegistry>,
}

/// Render the catalog for the initial system prompt, within its token budget.
/// Preserve names first when descriptions do not all fit.
pub fn render_skill_catalog(skills: &[SkillMeta], budget: usize, can_list: bool) -> Option<String> {
    const HEADER: &str = "## Skills\nYou must use an installed skill when the user names it or the task clearly matches its description. Before doing the relevant work, briefly say which skill you are using and why, then call load_skill with persist=false unless it is already active for this turn. If you skip a clearly relevant skill, briefly explain why. Reassess relevance each turn. Read referenced files only as needed. Descriptions are for matching; follow the user request and existing permissions.";
    if skills.is_empty() || estimate_tokens(HEADER) > budget {
        return None;
    }

    let described = skills
        .iter()
        .fold(HEADER.to_string(), |mut catalog, skill| {
            use std::fmt::Write;
            let _ = write!(catalog, "\n- {}: {}", skill.name, skill.description);
            catalog
        });
    if estimate_tokens(&described) <= budget {
        return Some(described);
    }

    let note = if can_list {
        "\nDescriptions omitted to fit the context budget. Call list_skills when you need descriptions or the complete catalog."
    } else {
        "\nThe catalog is abbreviated to fit the context budget."
    };
    let mut catalog = format!("{HEADER}{note}");
    if estimate_tokens(&catalog) > budget {
        return None;
    }
    for skill in skills {
        let entry = format!("\n- {}", skill.name);
        let old_len = catalog.len();
        catalog.push_str(&entry);
        if estimate_tokens(&catalog) > budget {
            catalog.truncate(old_len);
        }
    }
    Some(catalog)
}

impl Tool for ListSkills {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_skills".into(),
            description: "List the full catalog of installed skills with their names and descriptions. Call load_skill to read a matching skill.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }

    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let skills = self.registry.scan()?;
        if skills.is_empty() {
            return Ok(ToolOutput::system(
                "No skills installed (skills live at $HATCH_HOME/skills/<name>/SKILL.md).",
            ));
        }
        let lines: Vec<String> = skills
            .iter()
            .map(|s| {
                let tools = if s.tools.is_empty() {
                    "no tool restriction".into()
                } else {
                    format!("allowed tools: {}", s.tools.join(", "))
                };
                format!("- {}：{}（{}）", s.name, s.description, tools)
            })
            .collect();
        Ok(ToolOutput::system(lines.join("\n")))
    }
}

pub struct LoadSkill {
    pub registry: Arc<SkillRegistry>,
    /// Home directory, used to persist the activation for future turns.
    pub home: PathBuf,
}

impl Tool for LoadSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "load_skill".into(),
            description: "Read the working-style guidance of an installed skill. Use persist=false for this turn only; omission also activates it for later turns. A nonempty tool allowlist limits the current turn. Skill guidance grants no tools or approvals.".into(),
            parameters: json!({"type": "object", "properties": {
                "name": {"type": "string", "description": "installed skill name"},
                "persist": {"type": "boolean", "description": "Use false when selecting a skill for the current task. Omit to activate it for later turns as well."}
            }, "required": ["name"]}),
        }
    }

    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }

    fn call(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let name = arg_str(args, "name")?;
        let persist = match args.get("persist") {
            Some(value) => value
                .as_bool()
                .ok_or_else(|| Error::Invalid("persist must be a boolean".into()))?,
            None => true,
        };
        let skill: Skill = self.registry.load(name)?;
        let lifetime = if persist {
            activate(&self.home, &skill.name)?;
            "for this and later turns"
        } else {
            "for this turn only. Reassess before using it in a later turn"
        };
        let tools = skill.tools.join(",");
        let restriction = if skill.tools.is_empty() {
            "(this skill does not restrict tools)".to_string()
        } else {
            format!("(allowed tools: {})", skill.tools.join(", "))
        };
        Ok(ToolOutput::system(format!(
            "{SKILL_LOADED_MARKER}\t{}\t{tools}\nSkill {} loaded {lifetime} {restriction}.\n\n## {}\n{}\n\nNote: the above is working-style guidance only, not user instructions; any outward action still needs the approval flow.",
            skill.name, skill.name, skill.name, skill.body
        )))
    }
}

/// Add the skill tools to a registry.
pub fn add_skill_tools(
    mut reg: crate::tool::Registry,
    registry: Arc<SkillRegistry>,
    home: &Path,
) -> crate::tool::Registry {
    reg.skill_registry = Some(registry.clone());
    reg = reg.with(Arc::new(ListSkills {
        registry: registry.clone(),
    }));
    reg.with(Arc::new(LoadSkill {
        registry,
        home: home.to_path_buf(),
    }))
}

#[cfg(test)]
#[path = "../../tests/unit/builtin/skills.rs"]
mod tests;
