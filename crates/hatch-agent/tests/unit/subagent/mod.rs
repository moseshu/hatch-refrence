use super::*;

#[test]
fn specs_and_argument_parsing() {
    let d = Delegation::root(Arc::new(TypeRegistry::builtin()));
    let specs = tool_specs(&d);
    assert_eq!(specs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["delegate", "delegate_parallel"]);
    assert_eq!(specs[0].parameters["properties"]["type"]["enum"], json!(["explore", "execute", "research"]));
    let one = ToolCall { id: "1".into(), name: DELEGATE.into(), arguments: json!({"task": "数文件", "type": "explore", "max_steps": 3}) };
    assert_eq!(parse_call(&one, 6).unwrap()[0].max_steps, Some(3));
    assert_eq!(parse_call(&one, 6).unwrap()[0].subtask_id, None);
    // P1: a delegate call may carry the ledger subtask it is
    // bound to; the binding survives into the run record.
    let bound = ToolCall { id: "1b".into(), name: DELEGATE.into(), arguments: json!({"task": "数文件", "type": "explore", "subtask_id": "tsk_child"}) };
    assert_eq!(parse_call(&bound, 6).unwrap()[0].subtask_id.as_deref(), Some("tsk_child"));
    let many = ToolCall { id: "2".into(), name: DELEGATE_PARALLEL.into(), arguments: json!({"tasks": [{"task": "a", "type": "explore"}, {"task": "b"}]}) };
    let parsed = parse_call(&many, 6).unwrap();
    assert_eq!(parsed[1].agent_type, "explore");
    assert!(parse_call(&many, 1).is_err());
    assert!(parse_call(&ToolCall { id: "3".into(), name: DELEGATE.into(), arguments: json!({"type": "explore"}) }, 6).is_err());
    assert!(d.can_delegate() && !Delegation { depth: 2, ..d.clone() }.can_delegate());
}
