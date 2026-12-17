use super::*;

#[test]
fn render_keeps_head_and_tail_of_long_output() {
    let out = RunOutput {
        exit_code: Some(1),
        stdout: format!("START{}END", "x".repeat(500)),
        ..Default::default()
    };
    let text = out.render(90);
    assert!(text.contains("START"), "{text}");
    assert!(text.contains("END"), "verdict at the end must survive: {text}");
    assert!(text.contains("中间省略"), "{text}");
}

#[test]
fn transient_spawn_error_text_is_honest() {
    let e = Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "probe"));
    let text = spawn_error(&e, 3).to_string();
    assert!(text.contains("这次没执行，过会儿再试"), "{text}");
    assert!(text.contains("已重试 3 次"), "{text}");
    assert!(!text.contains("已完成") && !text.contains("已执行"), "{text}");
}

#[test]
fn permanent_spawn_error_text_fails_closed() {
    let e = Error::Io(std::io::Error::from_raw_os_error(2));
    let text = spawn_error(&e, 1).to_string();
    assert!(text.contains("不再重试"), "{text}");
    assert!(text.contains("命令未执行"), "{text}");
    assert!(!text.contains("过会儿再试"), "{text}");
}

#[test]
fn missing_helper_binary_fails_closed_at_once() {
    let dir = std::env::temp_dir().join(format!("hatch-sbx-retry-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let sandbox = Sandbox {
        mode: SandboxMode::Namespaces,
        helper: Some(HelperCmd { program: "/nonexistent/hatch-sandbox-helper".into(), prefix_args: vec![] }),
        limits: Limits::default(),
        max_output: 1024,
    };
    let err = sandbox
        .run_shell(&dir, &dir, "true", Duration::from_secs(5))
        .expect_err("a missing helper binary must fail");
    let text = err.to_string();
    assert!(text.contains("不再重试"), "{text}");
    assert!(text.contains("命令未执行"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
