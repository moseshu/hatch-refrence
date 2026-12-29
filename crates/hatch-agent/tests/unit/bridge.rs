use super::*;

fn spec(name: &str, desc: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: desc.into(),
        parameters: json!({"type": "object", "properties": {}}),
    }
}

fn sample_specs() -> Vec<ToolSpec> {
    vec![
        spec("memory_search", "搜索记忆"),
        spec("memory_explain", "查看某条记忆的来源与修订历史"),
        spec("shell_run", "执行 shell 命令"),
        spec("fs_glob", "按模式查找文件"),
        spec("list_skills", "列出已安装的技能"),
        spec("load_skill", "加载一个技能"),
        spec("browser_open", "打开一个网页"),
    ]
}

#[test]
fn split_keeps_hot_and_skills_listed() {
    let b = ToolBridge::from_specs(sample_specs());
    let listed: Vec<&str> = b.listed().iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        listed,
        [
            "memory_search",
            "shell_run",
            "list_skills",
            "load_skill",
            "browser_open",
            "find_tool",
            "use_tool"
        ]
    );
    let hidden: Vec<&str> = b.hidden().iter().map(|s| s.name.as_str()).collect();
    assert_eq!(hidden, ["memory_explain", "fs_glob"]);
    assert!(b.is_listed("memory_search") && b.is_hidden("fs_glob"));
    assert!(!b.is_listed("fs_glob") && !b.is_hidden("memory_search"));
    assert!(b.is_listed("browser_open") && !b.is_hidden("browser_open"));
}

#[test]
fn find_prefers_exact_name_then_bm25() {
    let b = ToolBridge::from_specs(sample_specs());
    assert_eq!(
        b.find("memory_explain")
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["memory_explain"]
    );
    let hits = b.find("查看记忆的来源");
    assert_eq!(hits[0].name, "memory_explain");
    let hits = b.find("按模式查找文件");
    assert_eq!(hits[0].name, "fs_glob");
    assert!(b.find("zzzqqq").is_empty());
    assert!(b.find("  ").is_empty());
}

#[test]
fn browser_tools_reachable_on_default_turn() {
    // Core browser interaction primitives are listed directly;
    // secondary browser tools stay hidden behind find_tool.
    let mut specs = sample_specs();
    specs.push(spec("browser_read", "读取当前页面的内容与元素编号"));
    specs.push(spec("browser_click", "点击页面上的元素"));
    specs.push(spec("browser_type", "向页面输入框输入文字"));
    specs.push(spec("browser_select", "选择下拉框选项"));
    specs.push(spec("browser_back", "返回浏览器上一页"));
    specs.push(spec("browser_find", "在当前页面查找文本"));
    let b = ToolBridge::from_specs(specs);
    for hot in [
        "browser_open",
        "browser_read",
        "browser_click",
        "browser_type",
        "browser_select",
    ] {
        assert!(b.is_listed(hot), "{hot} should be listed");
    }
    assert!(b.is_hidden("browser_back") && b.is_hidden("browser_find"));
    assert_eq!(
        b.find("browser_back")
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["browser_back"]
    );
    let hits = b.find("返回上一页");
    assert_eq!(hits[0].name, "browser_back");
    // find_tool's own description must name the hidden browser tools.
    let f = b.listed().iter().find(|s| s.name == FIND_TOOL).unwrap();
    assert!(f.description.contains("browser_back"), "{}", f.description);
    assert!(f.description.contains("browser_find"), "{}", f.description);
}

#[test]
fn find_caps_matches_and_surfaces_overflow_names() {
    let mut specs = vec![spec("memory_search", "搜索记忆")];
    for i in 0..8 {
        specs.push(spec(&format!("tool_{i}"), "查找文件内容"));
    }
    let b = ToolBridge::from_specs(specs);
    let (matches, more) = b.find_with_more("查找文件");
    assert_eq!(matches.len(), FIND_MATCHES_MAX);
    assert_eq!(more.len(), 8 - FIND_MATCHES_MAX);
    let hidden_names: Vec<&str> = b.hidden().iter().map(|s| s.name.as_str()).collect();
    let out = render_find_result_with_more(&matches, &more, &hidden_names);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["matches"].as_array().unwrap().len(), FIND_MATCHES_MAX);
    assert_eq!(v["more"].as_array().unwrap().len(), 8 - FIND_MATCHES_MAX);
    assert!(v["next"].as_str().unwrap().contains(more[0]), "{out}");
}

#[test]
fn find_supports_multi_name_exact_lookup() {
    let mut specs = sample_specs();
    specs.push(spec("browser_back", "Go back"));
    specs.push(spec("browser_find", "Find text"));
    let b = ToolBridge::from_specs(specs);
    let (matches, more) = b.find_with_more("browser_back, browser_find");
    let names: Vec<&str> = matches.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["browser_back", "browser_find"]);
    assert!(more.is_empty());
}

#[test]
fn find_tool_description_names_the_hidden_tools() {
    let b = ToolBridge::from_specs(sample_specs());
    let f = b.listed().iter().find(|s| s.name == FIND_TOOL).unwrap();
    assert!(
        f.description.contains("memory_explain"),
        "{}",
        f.description
    );
    assert!(f.description.contains("fs_glob"), "{}", f.description);
    // browser_open is hot now, so it must not appear in the hidden list.
    assert!(!f.description.contains("browser_open"), "{}", f.description);
}

#[test]
fn names_list_never_cuts_a_name() {
    let names: Vec<&str> = (0..30).map(|_| "averylongtoolname").collect();
    let s = names_list(&names, 60);
    assert!(s.len() <= 60 + "… and 29 more.".len());
    assert!(s.contains("more."), "{s}");
    assert!(!s.contains("averylongtoolnam,"), "{s}");
}

#[test]
fn parse_use_call_accepts_shape_only() {
    let (n, a) =
        parse_use_call(&json!({"name": "fs_glob", "arguments": {"pattern": "*.rs"}})).unwrap();
    assert_eq!(n, "fs_glob");
    assert_eq!(a, json!({"pattern": "*.rs"}));
    let (n, a) = parse_use_call(&json!({"name": "fs_glob"})).unwrap();
    assert_eq!((n, a), ("fs_glob".to_string(), json!({})));
    assert!(parse_use_call(&json!({})).is_err());
    assert!(parse_use_call(&json!({"name": "x", "arguments": "no"})).is_err());
    assert!(parse_use_call(&json!({"name": "  "})).is_err());
}

#[test]
fn render_find_result_round_trips() {
    let b = ToolBridge::from_specs(sample_specs());
    let hidden_names: Vec<&str> = b.hidden().iter().map(|s| s.name.as_str()).collect();
    let out = render_find_result(&b.find("查看记忆的来源"), &hidden_names);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["matches"][0]["name"], "memory_explain");
    assert!(v["matches"][0]["inputSchema"].is_object());
    let out = render_find_result(&[], &hidden_names);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["matches"].as_array().unwrap().len(), 0);
    assert!(
        v["next"].as_str().unwrap().contains("memory_explain"),
        "{out}"
    );
}

#[test]
fn discovery_never_directs_the_model_to_execute_a_match() {
    let tool = spec("dispatch", "Send a parcel");
    for more in [vec![], vec!["deliver"]] {
        let result = render_find_result_with_more(&[&tool], &more, &[]);
        let parsed: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["matches"][0]["name"], "dispatch");
        assert!(parsed["next"].as_str().unwrap().contains("still authorized"));
    }
}
