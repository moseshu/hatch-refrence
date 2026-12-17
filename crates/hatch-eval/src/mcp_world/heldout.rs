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
mod tests {
    use super::*;
    use crate::mcp_world::run_mcp_world;
    use serde_json::json;

    #[test]
    fn target_labels_must_be_visible_as_complete_values() {
        assert!(prompt_mentions_label(
            "登记样本ZX-8301和 ZX-8302。",
            "ZX-8301"
        ));
        assert!(prompt_mentions_label("登记蓝色布样。", "蓝色布样"));
        for prompt in [
            "登记两份样本。",
            "登记 ZX-83010。",
            "登记 OLD-ZX-8301。",
            "登记 zx-8301。",
        ] {
            assert!(!prompt_mentions_label(prompt, "ZX-8301"));
        }
        assert!(!prompt_mentions_label("登记两份样本。", " "));
    }

    #[test]
    fn independent_mcp_pack_runs_its_own_tools_only_after_target_validation() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds");
        let public = repo.join("unfamiliar-tools");
        let pack = tempfile::tempdir().unwrap();
        let load = |name| -> Value {
            serde_json::from_slice(&std::fs::read(public.join(name)).unwrap()).unwrap()
        };
        let mut spec = load("mcp-world.json");
        let mut metadata = load("capabilities.json");
        let save = |spec: &Value, metadata: &Value| -> McpWorld {
            for (file, data) in [("mcp-world.json", spec), ("capabilities.json", metadata)] {
                std::fs::write(pack.path().join(file), serde_json::to_vec(data).unwrap()).unwrap();
            }
            McpWorld::load(pack.path()).unwrap()
        };
        let problems = |world: &McpWorld| world.heldout_problems(pack.path(), &repo).join(" ");
        let copied = problems(&save(&spec, &metadata));
        for expected in ["领域", "种子", "请求与开发集重复", "缺少夹具定义的工具"]
        {
            assert!(copied.contains(expected), "{expected}: {copied}");
        }
        spec["seed"] = 29_961.into();
        spec["tasks"][0]["prompt"] = "生成 240 × 120 琥珀色雨棚标记，返回实际结果。".into();
        spec["tasks"][0]["tools"] = json!({
            "submit": {"name":"manufacture_canopy_marker", "description":"Create a marker in the canopy workshop.", "wrapper":"canopy_request", "keys":{"width":"columns", "height":"rows", "ink":"pigment", "retry":"previous"},
                "parameter_descriptions":{"width":"Number of columns", "height":"Number of rows", "ink":"Marker pigment", "retry":"Permit to replace"}},
            "poll": {"name":"track_canopy_marker", "description":"Use permit and position returned by the workshop.", "keys":{"ticket":"permit", "cursor":"position"},
                "parameter_descriptions":{"ticket":"Workshop permit", "cursor":"Last workshop position"}}
        });
        spec["tasks"][0]["response_keys"] = json!({
            "status":"phase", "ticket":"permit", "cursor":"position", "retryable":"can_replace",
            "reason":"cause", "artifact_id":"marker", "format":"encoding", "width":"columns",
            "height":"rows", "size_bytes":"volume", "error":"problem"
        });
        metadata["domain"] = "synthetic-canopy-fabrication".into();
        metadata["tasks"]["render-lumen-tile"][0]["abilities"] = json!([7]);
        assert!(problems(&save(&spec, &metadata)).contains("能力归属不完整"));
        metadata["tasks"]["render-lumen-tile"][0]["abilities"] = json!([8]);
        let original = McpWorld::load(&public).unwrap();
        let root = tempfile::tempdir().unwrap();
        let (_, catalog, _) = start_service(root.path(), original.seed, &original.tasks[0]).unwrap();
        let copied_key = &catalog["submit"].keys["width"];
        let mut reuse = spec.clone();
        reuse["tasks"][0]["tools"]["submit"]["keys"]["width"] = json!(copied_key);
        reuse["tasks"][0]["tools"]["submit"]["parameter_descriptions"]["width"] =
            json!("horizontal   pixel count");
        let rejected = problems(&save(&reuse, &metadata));
        assert!(rejected.contains("复用了开发集参数名"));
        assert!(rejected.contains("复用了开发集工具或参数说明"));
        assert!(!rejected.contains(copied_key));
        let mut unsupported = spec.clone();
        unsupported["tasks"][0]["allow_format_correction"] = json!(true);
        assert_eq!(
            problems(&save(&unsupported, &metadata)),
            "留出 MCP 世界含有不支持的纠错配置"
        );
        let world = save(&spec, &metadata);
        assert_eq!(problems(&world), "");
        let (mut client, catalog, _) =
            start_service(root.path(), world.seed, &world.tasks[0]).unwrap();
        let submit = &catalog["submit"];
        let tool = client
            .list_tools()
            .unwrap()
            .into_iter()
            .find(|tool| tool.name == submit.name)
            .unwrap();
        assert_eq!(
            tool.input_schema["properties"]["canopy_request"]["properties"]["columns"]["description"],
            "Number of columns"
        );
        let reply = client
            .call_tool(
                &submit.name,
                submit.arguments(&[
                    ("width", json!(240)),
                    ("height", json!(120)),
                    ("ink", json!("amber")),
                ]),
            )
            .unwrap();
        let wire = serde_json::to_value(reply).unwrap();
        assert_eq!(wire["structuredContent"]["phase"], "queued");
        assert!(wire["structuredContent"]["permit"].is_string());
        assert!(wire["structuredContent"]["ticket"].is_null());
        let report = run_mcp_world(&world, None, None).unwrap();
        assert!(
            report.checks.iter().all(|check| check.passed),
            "{}",
            report.render_markdown()
        );
        assert_eq!(
            report.tasks[0].catalog["submit"].name,
            "manufacture_canopy_marker"
        );
        assert_eq!(
            report.tasks[0].state.calls[0].arguments["canopy_request"]["columns"],
            240
        );
    }
}
