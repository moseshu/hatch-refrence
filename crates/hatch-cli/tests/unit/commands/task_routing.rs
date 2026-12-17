use super::*;

#[test]
fn each_goal_shape_routes_to_exactly_one_mode() {
    // Simple Q&A: direct answer.
    assert_eq!(route_goal(&GoalFeatures::default()), ExecutionMode::DirectAnswer);
    // Steps known, nothing else: fixed flow.
    let f = GoalFeatures { steps_known: true, ..Default::default() };
    assert_eq!(route_goal(&f), ExecutionMode::FixedFlow);
    // One observation-driven problem: bounded ReAct — even when
    // the steps are also known, observation wins.
    let f = GoalFeatures { single_observation_driven: true, steps_known: true, ..Default::default() };
    assert_eq!(route_goal(&f), ExecutionMode::BoundedReact);
    // Multi-stage / approval / external submit / long wait /
    // dependency / plan draft: Plan-and-Execute.
    for f in [
        GoalFeatures { multi_stage: true, ..Default::default() },
        GoalFeatures { needs_approval: true, ..Default::default() },
        GoalFeatures { has_external_submit: true, ..Default::default() },
        GoalFeatures { has_long_wait: true, ..Default::default() },
        GoalFeatures { has_dependency: true, ..Default::default() },
        GoalFeatures { has_plan_draft: true, ..Default::default() },
    ] {
        assert_eq!(route_goal(&f), ExecutionMode::PlanAndExecute, "{f:?}");
    }
    // Parallelizable + multi-stage: durable subtasks — it wins
    // over Plan-and-Execute.
    let f = GoalFeatures {
        independently_parallelizable: true,
        multi_stage: true,
        needs_approval: true,
        has_subtasks: true,
        ..Default::default()
    };
    assert_eq!(route_goal(&f), ExecutionMode::DurableSubtasks);
    // Parallelizable alone (no multi-stage) is not enough: a
    // single parallelizable problem is still a ReAct problem.
    let f = GoalFeatures {
        independently_parallelizable: true,
        single_observation_driven: true,
        ..Default::default()
    };
    assert_eq!(route_goal(&f), ExecutionMode::BoundedReact);
}

#[test]
fn mode_for_kind_covers_every_known_kind() {
    assert_eq!(mode_for_kind("meeting-brief"), Some(ExecutionMode::FixedFlow));
    assert_eq!(mode_for_kind("meeting-invite"), Some(ExecutionMode::FixedFlow));
    assert_eq!(mode_for_kind("weekly-report"), Some(ExecutionMode::FixedFlow));
    assert_eq!(mode_for_kind("react"), Some(ExecutionMode::BoundedReact));
    assert_eq!(mode_for_kind("plan"), Some(ExecutionMode::PlanAndExecute));
    assert_eq!(mode_for_kind("delegate-join"), Some(ExecutionMode::DurableSubtasks));
    assert_eq!(mode_for_kind("nope"), None);
}

#[test]
fn an_invalid_mode_is_refused_with_a_reason() {
    // Proposing fixed-flow for a multi-stage goal: refused, and
    // the message names the expected mode.
    let f = GoalFeatures { multi_stage: true, has_plan_draft: true, ..Default::default() };
    let err = validate_mode(ExecutionMode::FixedFlow, &f, "").unwrap_err();
    assert!(err.contains("plan-and-execute"), "{err}");
    // Proposing Plan-and-Execute without a plan draft: refused.
    let f = GoalFeatures { multi_stage: true, ..Default::default() };
    let err = validate_mode(ExecutionMode::PlanAndExecute, &f, "").unwrap_err();
    assert!(err.contains("计划草案"), "{err}");
    // Proposing durable subtasks without subtasks: refused.
    let f = GoalFeatures {
        independently_parallelizable: true,
        multi_stage: true,
        ..Default::default()
    };
    let err = validate_mode(ExecutionMode::DurableSubtasks, &f, "").unwrap_err();
    assert!(err.contains("子任务列表"), "{err}");
    // Proposing bounded ReAct for a plain question: refused —
    // a plain question routes to direct-answer, not ReAct.
    let err =
        validate_mode(ExecutionMode::BoundedReact, &GoalFeatures::default(), "").unwrap_err();
    assert!(err.contains("direct-answer"), "{err}");
    // Kind and mode disagreeing: refused even when the features
    // agree with the proposed mode.
    let f = GoalFeatures { single_observation_driven: true, ..Default::default() };
    let err = validate_mode(ExecutionMode::BoundedReact, &f, "meeting-brief").unwrap_err();
    assert!(err.contains("meeting-brief"), "{err}");
    // Unknown kind: refused (with features that do route to the
    // proposed mode, so the kind check is the one that fires).
    let f = GoalFeatures { steps_known: true, ..Default::default() };
    let err = validate_mode(ExecutionMode::FixedFlow, &f, "nope").unwrap_err();
    assert!(err.contains("未知任务 kind"), "{err}");
}

#[test]
fn a_valid_proposal_passes() {
    let f = GoalFeatures {
        multi_stage: true,
        has_plan_draft: true,
        ..Default::default()
    };
    assert!(validate_mode(ExecutionMode::PlanAndExecute, &f, "plan").is_ok());
    let f = GoalFeatures { single_observation_driven: true, ..Default::default() };
    assert!(validate_mode(ExecutionMode::BoundedReact, &f, "react").is_ok());
    let f = GoalFeatures { steps_known: true, ..Default::default() };
    assert!(validate_mode(ExecutionMode::FixedFlow, &f, "meeting-brief").is_ok());
    // No kind given: only the features are checked.
    assert!(validate_mode(ExecutionMode::FixedFlow, &f, "").is_ok());
}
