use super::*;

#[test]
fn status_roundtrip_and_terminal() {
    for s in [
        TaskStatus::Queued,
        TaskStatus::Running,
        TaskStatus::Waiting,
        TaskStatus::Blocked,
        TaskStatus::Done,
        TaskStatus::Failed,
        TaskStatus::Cancelled,
    ] {
        assert_eq!(TaskStatus::parse(s.as_str()), s);
    }
    assert!(TaskStatus::Done.is_terminal());
    assert!(TaskStatus::Failed.is_terminal());
    assert!(TaskStatus::Cancelled.is_terminal());
    assert!(!TaskStatus::Running.is_terminal());
    assert!(!TaskStatus::Blocked.is_terminal());
    assert_eq!(TaskStatus::parse("bogus"), TaskStatus::Failed);
}

#[test]
fn blocked_kind_roundtrip() {
    for k in [
        BlockedKind::None,
        BlockedKind::Approval,
        BlockedKind::Login,
        BlockedKind::MissingInfo,
        BlockedKind::Verification,
        BlockedKind::Paused,
        BlockedKind::Children,
        BlockedKind::Model,
        BlockedKind::Confirm,
        BlockedKind::Connection,
    ] {
        assert_eq!(BlockedKind::parse(k.as_str()), k);
    }
    assert_eq!(BlockedKind::parse(""), BlockedKind::None);
    assert_eq!(BlockedKind::parse("bogus"), BlockedKind::None);
}

#[test]
fn transition_table() {
    assert!(TaskStatus::can_transition_to(TaskStatus::Queued, TaskStatus::Running));
    assert!(TaskStatus::can_transition_to(TaskStatus::Queued, TaskStatus::Failed));
    assert!(TaskStatus::can_transition_to(TaskStatus::Running, TaskStatus::Waiting));
    assert!(TaskStatus::can_transition_to(TaskStatus::Running, TaskStatus::Blocked));
    assert!(TaskStatus::can_transition_to(TaskStatus::Running, TaskStatus::Done));
    assert!(TaskStatus::can_transition_to(TaskStatus::Waiting, TaskStatus::Running));
    assert!(TaskStatus::can_transition_to(TaskStatus::Blocked, TaskStatus::Running));
    assert!(TaskStatus::can_transition_to(TaskStatus::Blocked, TaskStatus::Failed));
    // Cancel is legal from any non-terminal state, terminal from none.
    assert!(TaskStatus::can_transition_to(TaskStatus::Queued, TaskStatus::Cancelled));
    assert!(TaskStatus::can_transition_to(TaskStatus::Running, TaskStatus::Cancelled));
    assert!(TaskStatus::can_transition_to(TaskStatus::Waiting, TaskStatus::Cancelled));
    assert!(TaskStatus::can_transition_to(TaskStatus::Blocked, TaskStatus::Cancelled));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Done, TaskStatus::Cancelled));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Cancelled, TaskStatus::Running));
    // Pause (task 5) is the only queued/waiting → blocked move.
    assert!(TaskStatus::can_transition_to(TaskStatus::Queued, TaskStatus::Blocked));
    assert!(TaskStatus::can_transition_to(TaskStatus::Waiting, TaskStatus::Blocked));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Done, TaskStatus::Blocked));
    // Illegal: anything out of a terminal state, and skips.
    assert!(!TaskStatus::can_transition_to(TaskStatus::Done, TaskStatus::Running));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Failed, TaskStatus::Running));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Queued, TaskStatus::Done));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Queued, TaskStatus::Waiting));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Waiting, TaskStatus::Done));
    assert!(TaskStatus::can_transition_to(TaskStatus::Blocked, TaskStatus::Queued));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Blocked, TaskStatus::Waiting));
    assert!(!TaskStatus::can_transition_to(TaskStatus::Running, TaskStatus::Queued));
}
