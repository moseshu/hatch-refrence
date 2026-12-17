use super::*;
use crate::builtin::ask_user::{answer_question, Choice};
use hatch_core::time::now as now_ts;
use hatch_policy::{ActionClass, NewApproval, SubmitOutcome};
use hatch_store::Db;
use serde_json::json;

#[test]
fn executor_echoes_the_answer_note() {
    let db = Db::open_in_memory().unwrap();
    let now = now_ts();
    let q = ApprovalQueue::new(&db);
    let id = match q
        .submit(
            &NewApproval {
                turn_id: String::new(),
                idempotency_key: "ask-exec-test".into(),
                kind: crate::builtin::ask_user::ASK_KIND.into(),
                class: ActionClass::ReadPersonal,
                title: "问题：选哪个".into(),
                preview: "问题: 选哪个".into(),
                payload: json!({"question": "选哪个", "options": [
                    {"label": "甲"}, {"label": "乙"}
                ], "allow_other": true}),
                reasons: vec![],
                origin: "test".into(),
                ttl: chrono::Duration::minutes(5),
            },
            &now,
        )
        .unwrap()
    {
        SubmitOutcome::Created(id) => id,
        SubmitOutcome::Existing(id, _) => id,
    };
    answer_question(&db, &id, Some(Choice::Index(0)), None, &now).unwrap();
    let ctx = ExecContext {
        db: &db,
        now,
        approval_id: &id,
        origin: "test",
        cancel: None,
    };
    let receipt = AskUserExecutor.execute(&json!({}), &ctx).unwrap();
    let v: Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(v["label"], "甲");
}
