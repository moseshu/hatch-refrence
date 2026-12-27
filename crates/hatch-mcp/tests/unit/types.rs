use super::*;
use serde_json::json;

#[test]
fn paginated_tool_lists_are_read_completely_or_not_at_all() {
    let pages = |p: Vec<serde_json::Value>| {
        move |cursor: Option<&str>| -> hatch_core::Result<serde_json::Value> {
            let i = cursor.map(|c| c.trim_start_matches('p').parse::<usize>().unwrap()).unwrap_or(0);
            Ok(p[i].clone())
        }
    };
    let all = list_all_tools(pages(vec![
        json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
        json!({"tools": [{"name": "b"}], "nextCursor": "p2"}),
        json!({"tools": [{"name": "c"}], "nextCursor": null}),
    ]))
    .unwrap();
    let names: Vec<&str> = all.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);

    // A tool on two pages, a looping cursor, or a malformed cursor.
    assert!(list_all_tools(pages(vec![
        json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
        json!({"tools": [{"name": "a"}]}),
    ]))
    .is_err());
    assert!(list_all_tools(pages(vec![
        json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
        json!({"tools": [{"name": "b"}], "nextCursor": "p1"}),
    ]))
    .is_err());
    assert!(list_all_tools(pages(vec![json!({"tools": [], "nextCursor": 7})])).is_err());
    // A broken later page fails the whole listing.
    assert!(list_all_tools(pages(vec![
        json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
        json!({"tools": "nope"}),
    ]))
    .is_err());
    // An endless server is cut off.
    let mut n = 0;
    assert!(list_all_tools(|_| {
        n += 1;
        Ok(json!({"tools": [], "nextCursor": format!("p{n}")}))
    })
    .is_err());
}

#[test]
fn tool_lists_parse_strictly() {
    let tools = parse_tool_list(&json!({"tools": [
        {"name": "a", "description": "x", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}},
        {"name": "b"},
    ]}))
    .unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].raw["annotations"]["readOnlyHint"], json!(true));
    assert_eq!(tools[1].input_schema, json!({}));
    assert!(parse_tool_list(&json!({"tools": []})).unwrap().is_empty());
    assert!(valid_tool_name("get-order.v2_x"));
    assert!(valid_server_name("lab_eu-1"));
    for bad in ["", "lab/eu", "lab:eu", "lab eu"] {
        assert!(!valid_server_name(bad), "{bad:?}");
    }
    for bad in [
        json!({}),
        json!({"tools": "not-a-list"}),
        json!({"tools": [1]}),
        json!({"tools": [{"description": "no name"}]}),
        json!({"tools": [{"name": "a", "description": 3}]}),
        json!({"tools": [{"name": "a", "inputSchema": "x"}]}),
        json!({"tools": [{"name": "a"}, {"name": "a"}]}),
        // Names that could pass for another tool, or blur the identity.
        json!({"tools": [{"name": "lookup"}, {"name": "lookup "}]}),
        json!({"tools": [{"name": " "}]}),
        json!({"tools": [{"name": "a/b"}]}),
        json!({"tools": [{"name": "lооkup"}]}),
        json!({"tools": [{"name": "x".repeat(129)}]}),
    ] {
        assert!(parse_tool_list(&bad).is_err(), "{bad}");
    }
}

#[test]
fn server_identity_covers_launch_and_credentials_but_not_name_or_timeouts() {
    let base = McpServerConfig {
        name: "lab".into(),
        command: "/usr/bin/env".into(),
        args: vec!["python3".into(), "server.py".into()],
        ..Default::default()
    };
    let id = base.identity();
    let same = McpServerConfig { name: "renamed".into(), timeout_secs: 5, enabled: true, trust_new_tools: true, ..base.clone() };
    assert_eq!(same.identity(), id);
    // What is declared about single tools belongs to those tools.
    let declared = |tools: &[&str]| McpServerConfig {
        read_only_tools: tools.iter().map(|t| t.to_string()).collect(),
        ..base.clone()
    };
    assert_eq!(declared(&["b", "a"]).identity(), id);
    assert_eq!(declared(&["b", "a", "b"]).identity_value(), declared(&["a", "b"]).identity_value());
    assert_eq!(server_part(&declared(&["a"]).identity_value()), base.identity_value());
    assert!(declares_read_only(&declared(&["a"]).identity_value(), "a"));
    assert!(!declares_read_only(&declared(&["a"]).identity_value(), "b"));
    assert!(!declares_read_only(&base.identity_value(), "a"));
    for changed in [
        McpServerConfig { args: vec!["python3".into(), "server.py".into(), "--profile=x".into()], ..base.clone() },
        McpServerConfig { command: "/usr/local/bin/env".into(), ..base.clone() },
        McpServerConfig { token_ref: Some("other".into()), ..base.clone() },
        McpServerConfig { transport: "http".into(), url: "http://127.0.0.1:1/mcp".into(), ..base.clone() },
    ] {
        assert_ne!(changed.identity(), id);
    }
}
