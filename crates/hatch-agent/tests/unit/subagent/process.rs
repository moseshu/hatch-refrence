use super::*;

#[test]
fn task_and_result_round_trip() {
    let task = ProcessTask {
        run_id: "sa_1".into(),
        agent_type: "explore".into(),
        task: "数文件".into(),
        instructions: String::new(),
        max_steps: 12,
        depth: 1,
        max_depth: 2,
        max_parallel: 3,
        max_tasks: 6,
        session: "ses_1".into(),
        parent_ref: "session:ses_1".into(),
        tainted: false,
        origin: "subagent:sa_1".into(),
        user_name: "用户".into(),
        user_email: String::new(),
        tz: "Asia/Shanghai".into(),
        workload: "main".into(),
        tools: vec!["fs_read".into()],
        memory_context: vec!["[c1] 偏好短回复".into()],
        skills: vec![],
        home: None,
        workspace: None,
        scratch_dir: PathBuf::from("/tmp/sa_1"),
        timeout_secs: 600,
        grants: vec![],
        tool_versions: Default::default(),
    };
    let line = serde_json::to_string(&task).unwrap();
    let back: ProcessTask = serde_json::from_str(&line).unwrap();
    assert_eq!(back.run_id, "sa_1");
    assert_eq!(back.memory_context.len(), 1);
    let ev = ChildEvent::Result(ChildResult {
        status: "completed".into(),
        error: String::new(),
        answer: Some("3 个文件".into()),
        steps: 2,
        model_calls: 2,
        prompt_tokens: 10,
        completion_tokens: 5,
        tainted: false,
        approvals: vec![],
        consumed_grants: vec![],
        grants_reported: true,
        unavailable_tools: vec![],
    });
    let line = serde_json::to_string(&ev).unwrap();
    assert!(matches!(
        serde_json::from_str::<ChildEvent>(&line).unwrap(),
        ChildEvent::Result(_)
    ));
    let p = ChildEvent::Progress {
        kind: "tool_call".into(),
        detail: "fs_list .".into(),
    };
    let line = serde_json::to_string(&p).unwrap();
    assert!(line.contains("\"type\":\"progress\""));
}
