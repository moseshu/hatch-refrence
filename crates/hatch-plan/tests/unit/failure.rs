use super::*;

#[test]
fn ambiguous_is_always_needs_human() {
    assert_eq!(
        classify_failure("anything at all", true),
        FailureKind::NeedsHuman
    );
    assert_eq!(
        classify_failure("timeout after 30s", true),
        FailureKind::NeedsHuman,
        "ambiguity beats even a transient-looking error"
    );
}

#[test]
fn approval_outcomes_need_a_human() {
    assert_eq!(
        classify_failure("审批 apr_1 已被拒绝", false),
        FailureKind::NeedsHuman
    );
    assert_eq!(
        classify_failure("审批 apr_1 已过期", false),
        FailureKind::NeedsHuman
    );
    assert_eq!(
        classify_failure("审批 apr_1 已随计划版本失效", false),
        FailureKind::NeedsHuman
    );
    assert_eq!(
        classify_failure(
            "审批 apr_1 执行失败：时段冲突：10:00–11:00 已有日程《已有会》，不会重复建日程",
            false
        ),
        FailureKind::NeedsHuman,
        "时段冲突要人另选时间，不能当成调用写错了"
    );
}

#[test]
fn transient_signals_retry() {
    for error in [
        "read timed out after 30s",
        "503 Service Unavailable",
        "rate limit exceeded, try again later",
        "服务暂时不可用",
        "连接超时",
    ] {
        assert_eq!(
            classify_failure(error, false),
            FailureKind::Transient,
            "error: {error}"
        );
    }
}

#[test]
fn everything_else_is_permanent() {
    for error in [
        "file not found: /no/such/path",
        "unknown tool `nope`",
        "invalid arguments: missing `to`",
        "delivery does not match expected",
        "审批 apr_1 执行失败",
    ] {
        assert_eq!(
            classify_failure(error, false),
            FailureKind::Permanent,
            "error: {error}"
        );
    }
}

#[test]
fn recovery_routing() {
    assert_eq!(recovery_for(FailureKind::Transient), Recovery::Retry);
    assert_eq!(recovery_for(FailureKind::Permanent), Recovery::FailTask);
    assert_eq!(
        recovery_for(FailureKind::NeedsHuman),
        Recovery::BlockForHuman
    );
    assert_eq!(
        FailureKind::parse("transient"),
        Some(FailureKind::Transient)
    );
    assert_eq!(FailureKind::parse("bogus"), None);
}
