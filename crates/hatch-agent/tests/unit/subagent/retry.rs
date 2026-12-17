use super::*;

fn transient_failure() -> SpawnFailure {
    SpawnFailure {
        message: "cannot start the sub-agent process（/bin/hatch）：Connection refused (os error 111)".into(),
        transient: true,
        attempts: 3,
        cause_class: "transient failure",
    }
}

fn permanent_failure() -> SpawnFailure {
    SpawnFailure {
        message: "cannot start the sub-agent process（/nonexistent/hatch）：No such file or directory (os error 2)".into(),
        transient: false,
        attempts: 1,
        cause_class: "configuration error",
    }
}

#[test]
fn transient_note_has_the_verbatim_retry_line() {
    let note = spawn_fallback_note(&transient_failure());
    assert!(note.contains("did not happen this time; try again later"), "{note}");
    assert!(note.contains("retried 3 times"), "{note}");
    assert!(note.contains("ran in-process instead"), "{note}");
    assert!(!note.contains("completed"), "{note}");
}

#[test]
fn permanent_note_names_the_cause_and_fails_closed() {
    let note = spawn_fallback_note(&permanent_failure());
    assert!(note.contains("configuration error"), "{note}");
    assert!(note.contains("not retried"), "{note}");
    assert!(note.contains("ran in-process instead"), "{note}");
    assert!(!note.contains("try again later"), "{note}");
    assert!(!note.contains("completed"), "{note}");
}

#[test]
fn io_classification_matrix() {
    let missing = std::io::Error::from_raw_os_error(2);
    let f = SpawnFailure::from_io(&missing, "cannot start the sub-agent process".into());
    assert!(!f.transient);
    assert_eq!(f.cause_class, "configuration error");

    let refused = std::io::Error::new(ErrorKind::ConnectionRefused, "probe");
    let f = SpawnFailure::from_io(&refused, "无法创建子代理 socket".into());
    assert!(f.transient);
    assert_eq!(f.cause_class, "transient failure");

    let denied = std::io::Error::new(ErrorKind::PermissionDenied, "probe");
    let f = SpawnFailure::from_io(&denied, "无法创建子代理工作区".into());
    assert!(!f.transient);
    assert_eq!(f.cause_class, "permission denied");
}

#[test]
fn missing_binary_spawn_fails_closed_with_one_attempt() {
    use crate::subagent::process::ProcessTask;
    let scratch = std::env::temp_dir()
        .join(format!("hatch-sa-retry-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()));
    let task = ProcessTask {
        run_id: "sa_retry".into(),
        agent_type: "explore".into(),
        task: "数文件".into(),
        instructions: String::new(),
        max_steps: 3,
        depth: 1,
        max_depth: 2,
        max_parallel: 3,
        max_tasks: 6,
        session: "ses_1".into(),
        parent_ref: "session:ses_1".into(),
        tainted: false,
        origin: "subagent:sa_retry".into(),
        user_name: "用户".into(),
        user_email: String::new(),
        tz: "Asia/Shanghai".into(),
        workload: "main".into(),
        tools: vec![],
        memory_context: vec![],
        skills: vec![],
        home: None,
        workspace: None,
        scratch_dir: scratch.clone(),
        timeout_secs: 600,
        grants: vec![],
        tool_versions: Default::default(),
    };
    let err = match spawn_child(&task, Path::new("/nonexistent/hatch-binary")) {
        Ok(_) => panic!("a missing binary must fail"),
        Err(e) => e,
    };
    assert!(!err.transient, "{err:?}");
    assert_eq!(err.attempts, 1, "{err:?}");
    assert_eq!(err.cause_class, "configuration error", "{err:?}");
    assert!(err.message.contains("cannot start the sub-agent process"), "{err:?}");
    let _ = std::fs::remove_dir_all(&scratch);
}
