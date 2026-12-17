use super::*;
use chrono::TimeZone;

fn now() -> Timestamp {
    chrono::Utc.with_ymd_and_hms(2026, 11, 3, 8, 0, 0).unwrap()
}

#[test]
fn status_machine_allows_only_the_documented_moves() {
    assert!(GoalStatus::Active.can_transition_to(GoalStatus::Paused));
    assert!(GoalStatus::Active.can_transition_to(GoalStatus::Completed));
    assert!(GoalStatus::Active.can_transition_to(GoalStatus::Abandoned));
    assert!(GoalStatus::Paused.can_transition_to(GoalStatus::Active));
    assert!(!GoalStatus::Completed.can_transition_to(GoalStatus::Active));
    assert!(!GoalStatus::Completed.can_transition_to(GoalStatus::Paused));
    assert!(!GoalStatus::Abandoned.can_transition_to(GoalStatus::Active));
    assert!(!GoalStatus::Active.can_transition_to(GoalStatus::Active));
}

#[test]
fn create_list_transition_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = GoalStore::new(dir.path());
    let g = store.create("学英语口语", &now()).unwrap();
    assert_eq!(g.status, GoalStatus::Active);
    assert!(store.dir(&g.id).join("GOAL.md").exists());
    assert!(store.dir(&g.id).join("files").is_dir());
    assert!(store.dir(&g.id).join("hidden_files").is_dir());
    let g = store.transition(&g.id, GoalStatus::Paused, &now()).unwrap();
    assert_eq!(g.status, GoalStatus::Paused);
    let g = store.transition(&g.id, GoalStatus::Active, &now()).unwrap();
    assert_eq!(g.status, GoalStatus::Active);
    let g = store.transition(&g.id, GoalStatus::Completed, &now()).unwrap();
    assert_eq!(g.status, GoalStatus::Completed);
    assert!(store.transition(&g.id, GoalStatus::Active, &now()).is_err(), "terminal state must not reopen");
    assert_eq!(store.list().unwrap().len(), 1);
    assert!(store.get("no-such-goal").is_err());
    assert!(store.get("../escape").is_err());
}

#[test]
fn attention_levels_follow_the_rule() {
    let t = now();
    let old = t - chrono::Duration::days(10);
    assert_eq!(attention_level(GoalStatus::Active, 1, &old, &t), Attention::UserActionRequired);
    assert_eq!(attention_level(GoalStatus::Active, 0, &t, &t), Attention::NewInformation);
    assert_eq!(attention_level(GoalStatus::Active, 0, &old, &t), Attention::DoesNotNeedAttention);
    assert_eq!(attention_level(GoalStatus::Completed, 3, &t, &t), Attention::DoesNotNeedAttention);
    assert_eq!(attention_level(GoalStatus::Abandoned, 3, &t, &t), Attention::DoesNotNeedAttention);
    assert_eq!(attention_level(GoalStatus::Paused, 0, &old, &t), Attention::DoesNotNeedAttention);
}

#[test]
fn goal_md_parses_and_rejects_bad_status() {
    let g = Goal::parse("goal_x", "# 标题\nstatus: paused\ncreated: 2026-11-03T08:00:00Z\nupdated: 2026-11-03T09:00:00Z\n\n一些笔记\n").unwrap();
    assert_eq!(g.title, "标题");
    assert_eq!(g.status, GoalStatus::Paused);
    assert_eq!(g.body, "一些笔记");
    assert!(Goal::parse("goal_x", "# 标题\nstatus: done\ncreated: 2026-11-03T08:00:00Z\n").is_err());
    assert!(Goal::parse("goal_x", "status: active\ncreated: 2026-11-03T08:00:00Z\n").is_err());
}
