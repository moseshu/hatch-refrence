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
