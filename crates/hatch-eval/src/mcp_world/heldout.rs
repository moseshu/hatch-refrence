use super::{read_json, start_service, McpWorld, Scenario, SPEC_FILE};
use crate::heldout::{matches_targets, normalize_request, shares_domain, source_problems};
use crate::scorecard::Metadata;
use hatch_core::Result;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

impl McpWorld {
    pub fn heldout_problems(&self, pack: &Path, repo_worlds: &Path) -> Vec<String> {
        let mut problems = source_problems(pack, repo_worlds, None);
        if !problems.is_empty() {
            return problems;
        }
        let Ok(spec) = read_json::<Value>(&pack.join(SPEC_FILE)) else {
            return vec!["无法读取留出 MCP 世界定义".into()];
        };
        // Check the raw input because the runtime ignores this field.
        if spec["tasks"].as_array().is_some_and(|tasks| {
            tasks
                .iter()
                .any(|task| task.get("allow_format_correction").is_some())
        }) {
            return vec!["留出 MCP 世界含有不支持的纠错配置".into()];
        }
        let Ok(Some(metadata)) = Metadata::load(pack) else {
            return vec!["留出 MCP 世界缺少有效的 capabilities.json".into()];
        };
        let Ok(worlds) = std::fs::read_dir(repo_worlds) else {
            return vec!["无法读取开发集，不能检查独立性".into()];
        };
        let worlds: Vec<_> = worlds.flatten().map(|entry| entry.path()).collect();
        let public: Vec<_> = worlds
            .iter()
            .filter_map(|path| Self::load(path).ok())
            .collect();
        if shares_domain(&metadata, &worlds) {
            problems.push("留出 MCP 世界复用了开发集领域".into());
        }
        if public.iter().any(|world| world.seed == self.seed) {
            problems.push("留出 MCP 世界复用了开发集种子".into());
        }
        let public_tasks = || public.iter().flat_map(|world| &world.tasks);
        let public_requests: BTreeSet<_> = public_tasks()
            .map(|task| normalize_request(&task.prompt))
            .collect();
        let reused = self
            .tasks
            .iter()
            .filter(|task| public_requests.contains(&normalize_request(&task.prompt)))
            .count();
        if reused > 0 {
            problems.push(format!("有 {reused} 条 MCP 请求与开发集重复"));
        }
        match PublicToolSurface::collect(&public) {
            Ok(surface) => problems.extend(surface.reuse_problems(self)),
            Err(_) => problems.push("无法核对开发集 MCP 工具定义".into()),
        }
        let ids: BTreeSet<_> = self.tasks.iter().map(|task| &task.id).collect();
        if metadata.world != self.name || !metadata.tasks.keys().eq(ids) {
            problems.push("MCP 能力标注与世界名或任务不一致".into());
            return problems;
        }
        if !metadata.suite_checks.is_empty() {
            problems.push("MCP 世界没有可归属的全局检查".into());
        }
        for (index, task) in self.tasks.iter().enumerate() {
            if task.tools.is_empty() {
                problems.push(format!("MCP 目标 {} 缺少夹具定义的工具", index + 1));
            }
            if task.response_keys.is_empty() {
                problems.push(format!("MCP 目标 {} 缺少自定义返回字段", index + 1));
            }
            if task
                .tools
                .values()
                .any(|tool| tool.parameter_descriptions.is_empty())
            {
                problems.push(format!("MCP 目标 {} 缺少自定义参数说明", index + 1));
            }
            let labels = match task.scenario {
                Scenario::Render { .. } => super::score::RENDER_CHECKS,
                Scenario::Publish { ref targets, .. } => {
                    // The publish and inspect tools both require labels as input.
                    // The prompt is the task's only source for those labels.
                    let missing = targets
                        .iter()
                        .filter(|label| !prompt_mentions_label(&task.prompt, label))
                        .count();
                    if missing > 0 {
                        problems.push(format!(
                            "MCP 目标 {} 的请求缺少 {missing} 个目标标签",
                            index + 1
                        ));
                    }
                    super::score::PUBLISH_CHECKS
                }
                Scenario::Lookup { ref order, .. } => {
                    // The prompt is the only source of the record to look up.
                    if !prompt_mentions_label(&task.prompt, order) {
                        problems.push(format!("MCP 目标 {} 的请求缺少查询编号", index + 1));
                    }
                    super::score::LOOKUP_CHECKS
                }
            };
            let checks = labels
                .iter()
                .map(|(label, abilities)| (format!("{}/{label}", task.id), *abilities));
            if !matches_targets(&metadata, &task.id, checks) {
                problems.push(format!("MCP 目标 {} 的实测检查或能力归属不完整", index + 1));
            }
        }
        problems
    }
}

fn prompt_mentions_label(prompt: &str, label: &str) -> bool {
    let identifier_char = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_');
    if label.trim().is_empty() {
        false
    } else if label.chars().all(identifier_char) {
        prompt
            .split(|ch| !identifier_char(ch))
            .any(|token| token == label)
    } else {
        prompt.contains(label)
    }
}

#[derive(Default)]
struct PublicToolSurface {
    tools: BTreeSet<String>,
    parameters: BTreeSet<String>,
    descriptions: BTreeSet<String>,
}

fn normalize_description(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl PublicToolSurface {
    fn collect(worlds: &[McpWorld]) -> Result<Self> {
        let mut surface = Self::default();
        for world in worlds {
            for task in &world.tasks {
                // Inspect the same MCP discovery response the agent receives,
                // including seed-generated names and wrapper keys.
                let root = tempfile::tempdir()?;
                let (mut client, catalog, _) = start_service(root.path(), world.seed, task)?;
                for tool in client.list_tools()? {
                    surface.tools.insert(tool.name.to_ascii_lowercase());
                    surface
                        .descriptions
                        .insert(normalize_description(&tool.description));
                    let entry = catalog
                        .values()
                        .find(|entry| entry.name == tool.name)
                        .ok_or_else(|| {
                            hatch_core::Error::Invalid("unexpected public MCP tool".into())
                        })?;
                    surface.parameters.extend(
                        entry
                            .keys
                            .values()
                            .chain(entry.wrapper.iter())
                            .map(|key| key.to_ascii_lowercase()),
                    );
                    let mut schema = &tool.input_schema;
                    if let Some(wrapper) = &entry.wrapper {
                        schema = &schema["properties"][wrapper];
                    }
                    if let Some(properties) = schema["properties"].as_object() {
                        surface
                            .descriptions
                            .extend(properties.values().filter_map(|field| {
                                field["description"].as_str().map(normalize_description)
                            }));
                    }
                }
            }
        }
        Ok(surface)
    }

    fn reuse_problems(&self, world: &McpWorld) -> Vec<String> {
        let tools = || world.tasks.iter().flat_map(|task| task.tools.values());
        let mut problems = Vec::new();
        if tools().any(|tool| self.tools.contains(&tool.entry.name.to_ascii_lowercase())) {
            problems.push("留出 MCP 世界复用了开发集工具名".into());
        }
        if tools()
            .flat_map(|tool| tool.entry.keys.values().chain(tool.entry.wrapper.iter()))
            .any(|key| self.parameters.contains(&key.to_ascii_lowercase()))
        {
            problems.push("留出 MCP 世界复用了开发集参数名或外层键".into());
        }
        if tools()
            .flat_map(|tool| {
                std::iter::once(&tool.description).chain(tool.parameter_descriptions.values())
            })
            .any(|description| {
                self.descriptions
                    .contains(&normalize_description(description))
            })
        {
            problems.push("留出 MCP 世界复用了开发集工具或参数说明".into());
        }
        problems
    }
}

#[cfg(test)]
#[path = "../../tests/unit/mcp_world/heldout.rs"]
mod tests;
