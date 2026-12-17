use hatch_mcp::{mcp_tool, AnyClient, Client, McpServerConfig};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn fake_cfg() -> McpServerConfig {
    McpServerConfig {
        name: "fake".into(),
        command: env!("CARGO_BIN_EXE_fake-mcp-server").into(),
        args: vec![],
        env: vec![],
        token_ref: None,
        timeout_secs: 10,
        enabled: true,
        ..Default::default()
    }
}

fn connect_fake() -> Client {
    Client::connect(&fake_cfg(), &HashMap::new(), None).expect("connect to fake server")
}

#[test]
fn connect_and_ping() {
    let mut c = connect_fake();
    c.ping().unwrap();
}

#[test]
fn list_tools_returns_echo_and_add() {
    let mut c = connect_fake();
    let tools = c.list_tools().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["echo", "add"]);
    assert!(tools[0].description.contains("echoes"));
}

#[test]
fn call_echo_round_trips() {
    let mut c = connect_fake();
    let args = json!({"hello": "world"});
    let r = c.call_tool("echo", args.clone()).unwrap();
    let text = r["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, serde_json::to_string(&args).unwrap());
}

#[test]
fn call_add_returns_sum() {
    let mut c = connect_fake();
    let r = c.call_tool("add", json!({"a": 1, "b": 2})).unwrap();
    assert_eq!(r["content"][0]["text"].as_str().unwrap(), "3");
}

#[test]
fn unknown_tool_returns_error() {
    let mut c = connect_fake();
    assert!(c.call_tool("nope", json!({})).is_err());
}

#[test]
fn list_resources_and_prompts() {
    let mut c = connect_fake();
    assert!(c.list_resources().unwrap().is_empty());
    assert!(c.list_prompts().unwrap().is_empty());
    assert!(c.read_resource("fake://x").is_err());
}

#[test]
fn connect_to_missing_command_fails() {
    let cfg = McpServerConfig {
        command: "/nonexistent/definitely-not-a-command".into(),
        ..fake_cfg()
    };
    let r = Client::connect(&cfg, &HashMap::new(), None);
    assert!(r.is_err(), "spawn of a missing command must fail honestly");
}

#[test]
fn mcp_tool_spec_name() {
    let mut c = connect_fake();
    let info = c
        .list_tools()
        .unwrap()
        .into_iter()
        .find(|t| t.name == "echo")
        .unwrap();
    let tool = mcp_tool(
        "fake",
        fake_cfg().identity_value(),
        info,
        0,
        Arc::new(Mutex::new(AnyClient::Stdio(c))),
    );
    assert_eq!(tool.spec().name, "mcp_fake_echo");
    assert_eq!(tool.name(), "mcp_fake_echo");
}
