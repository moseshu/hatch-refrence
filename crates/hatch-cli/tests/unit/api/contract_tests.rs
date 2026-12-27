//! What the published contract promises a client about path parameters,
//! state conflicts and why a task waits. Each HTTP test drives a real
//! local daemon (see [`super::server_tests`]).

use super::routes::path_segments;
use super::server_tests::{authed, env, raw, start, Env};
use crate::commands::task_resident::ResidentWorker;
use crate::commands::task_run_params::RunParams;
use crate::commands::task_waiting::{wait_reason, WaitReason};
use hatch_core::time::now;
use hatch_memory::{Importance, MemoryStore};
use hatch_policy::{ActionClass, ApprovalQueue, NewApproval};
use hatch_tasks::{TaskRunParams, TaskStore, UnitStore};
use hatch_tools::builtin::ask_user::{AskOption, AskUserPayload, ASK_KIND};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;

fn call(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    let auth = authed("tok-123");
    let auth: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (status, _, text) = raw(addr, method, path, &auth, body);
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn assert_conflict(reply: (u16, Value), what: &str) {
    assert_eq!(reply.0, 409, "{what}: {}", reply.1);
    assert_eq!(reply.1["error"]["code"], "conflict", "{what}");
}

fn new_task(env: &Env) -> String {
    TaskStore::new(&env.ctx.app.db)
        .create("react", "比较两种方案", "api", "", 3, None, &now())
        .unwrap()
        .id
}

#[test]
fn path_segments_are_decoded_after_splitting() {
    let ok = |p: &str| path_segments(p).unwrap();
    assert_eq!(ok("/v1/people/alex%40corp.example"), ["v1", "people", "alex@corp.example"]);
    assert_eq!(ok("/v1/jobs/%E6%99%A8%E6%8A%A5"), ["v1", "jobs", "晨报"]);
    assert_eq!(ok("/v1/people/a+b@corp.example"), ["v1", "people", "a+b@corp.example"]);
    assert_eq!(ok("/v1/jobs/100%25"), ["v1", "jobs", "100%"]);
    // Decoded once only.
    assert_eq!(ok("/v1/jobs/%2540"), ["v1", "jobs", "%40"]);
    for refused in ["%2F", "a%2fb", "%2e%2E", "..", ".", "a%5Cb", "%00", "%0A", "%", "%4", "%zz", "%+4", "%FF"] {
        let e = path_segments(&format!("/v1/goals/{refused}")).unwrap_err();
        assert_eq!((e.status, e.code), (400, "invalid_request"), "{refused}");
    }
}

#[test]
fn an_encoded_address_finds_the_person() {
    let env = env();
    MemoryStore::new(&env.ctx.app.db)
        .people()
        .upsert("alex@corp.example", "Alex", Importance::Normal, "")
        .unwrap();
    let (addr, shutdown) = start(&env, Some("tok-123".into()), 1000);
    for path in ["alex%40corp.example", "alex@corp.example"] {
        let (status, person) = call(addr, "GET", &format!("/v1/memory/people/{path}"), "");
        assert_eq!(status, 200, "{path}");
        assert_eq!(person["email"], "alex@corp.example");
    }
    let (status, _) = call(addr, "GET", "/v1/goals/..%2F..%2Fsecret", "");
    assert_eq!(status, 400);
    // The two streams share the rule: refused before any stream starts.
    let auth = [("Authorization", "Bearer tok-123"), ("Accept", "text/event-stream")];
    let (status, _, _) = raw(addr, "GET", "/v1/tasks/a%2Fb/events", &auth, "");
    assert_eq!(status, 400);
    // An encoded spelling of a public path is not public.
    let (status, _, _) = raw(addr, "GET", "/v1/%68ealth", &[], "");
    assert_eq!(status, 401);
    shutdown.store(true, Ordering::SeqCst);
}

#[test]
fn a_task_state_that_does_not_allow_the_request_is_a_conflict() {
    let env = env();
    let id = new_task(&env);
    let (addr, shutdown) = start(&env, Some("tok-123".into()), 1000);
    let post = |action: &str, body: &str| call(addr, "POST", &format!("/v1/tasks/{id}/{action}"), body);

    assert_conflict(post("resume", "{}"), "resume a task that is not held");
    assert_conflict(post("resume", r#"{"max_model_calls": 9}"#), "raise a budget that is not spent");
    assert_eq!(post("command", r#"{"expected_version": 1, "summary": "先看价格"}"#).0, 200);
    assert_conflict(post("command", r#"{"expected_version": 1, "summary": "再看时间"}"#), "stale version");
    // Stale wins over a step that can no longer be found.
    let gone = r#"{"expected_version": 1, "summary": "改", "edit": {"step": "s9", "title": "x"}}"#;
    assert_conflict(post("command", gone), "stale version with an edit");
    // Current version: the request itself is what is wrong.
    let unknown = r#"{"expected_version": 2, "summary": "改", "edit": {"step": "s9", "title": "x"}}"#;
    assert_eq!(post("command", unknown).0, 400);
    assert_eq!(post("command", r#"{"summary": "缺版本"}"#).0, 400);

    assert_eq!(post("cancel", "{}").0, 200);
    assert_conflict(post("pause", "{}"), "pause a cancelled task");
    assert_conflict(post("cancel", "{}"), "cancel twice");

    for action in ["pause", "resume", "cancel"] {
        let (status, _) = call(addr, "POST", &format!("/v1/tasks/task_nope/{action}"), "{}");
        assert_eq!(status, 404, "{action}");
    }
    let (status, _) = call(addr, "POST", "/v1/tasks/task_nope/command", gone);
    assert_eq!(status, 404);
    shutdown.store(true, Ordering::SeqCst);
}

#[test]
fn a_question_is_answered_once() {
    let env = env();
    let option = |label: &str| AskOption { label: label.into(), description: String::new() };
    let payload = AskUserPayload {
        question: "选哪个".into(),
        options: vec![option("甲"), option("乙")],
        allow_other: false,
    };
    let approval = NewApproval {
        turn_id: String::new(),
        idempotency_key: "contract-question".into(),
        kind: ASK_KIND.into(),
        class: ActionClass::ReadPersonal,
        title: "问题：选哪个".into(),
        preview: payload.preview(),
        payload: serde_json::to_value(&payload).unwrap(),
        reasons: vec![],
        origin: "test".into(),
        ttl: chrono::Duration::hours(1),
    };
    let id = ApprovalQueue::new(&env.ctx.app.db).submit(&approval, &now()).unwrap().id().to_string();
    let (addr, shutdown) = start(&env, Some("tok-123".into()), 1000);
    let answer = |body: &str| call(addr, "POST", &format!("/v1/questions/{id}/answer"), body);
    assert_eq!(answer(r#"{"choice": 7}"#).0, 400);
    assert_eq!(answer(r#"{"choice": 1}"#).0, 200);
    assert_conflict(answer(r#"{"choice": 0}"#), "answer twice");
    shutdown.store(true, Ordering::SeqCst);
}

/// What a waiting task says is what the resident worker then does.
#[test]
fn a_waiting_task_says_whether_it_goes_on_by_itself() {
    // (parameters stored, retries allowed, budget spent) → the reason
    let cases = [
        (true, 3, false, "retry"),
        (true, 0, false, "retries_exhausted"),
        (true, 3, true, "budget"),
        (true, 0, true, "budget"),
        (false, 3, false, "not_runnable"),
    ];
    for (stored, retries, spent, reason) in cases {
        let env = env();
        let db = &env.ctx.app.db;
        let store = TaskStore::new(db);
        let id = store.create("react", "比较两种方案", "api", "", retries, None, &now()).unwrap().id;
        if stored {
            RunParams::from_create_body(&json!({"title": "比较两种方案"}))
                .unwrap()
                .save(db, &id, &now())
                .unwrap();
        }
        let (addr, shutdown) = start(&env, Some("tok-123".into()), 1000);
        let shown = || {
            let (_, one) = call(addr, "GET", &format!("/v1/tasks/{id}"), "");
            let (_, all) = call(addr, "GET", "/v1/tasks", "");
            assert_eq!(all["tasks"][0]["waiting_reason"], one["waiting_reason"]);
            one["waiting_reason"].clone()
        };
        assert_eq!(shown(), json!(""), "not waiting yet");
        store.set_budget(&id, 5, &now()).unwrap();
        let running = store.start(&id, "w1", 60, &now()).unwrap();
        let lease = running.lease();
        let calls = if spent { 5 } else { 0 };
        for _ in 0..calls {
            let counted = UnitStore::new(db).reserve_model_call(&id, lease.as_ref().unwrap(), &now());
            assert!(counted.unwrap());
        }
        store.wait(&id, lease.as_ref(), "稍后重试", &now()).unwrap();
        assert_eq!(shown(), json!(reason), "{stored} {retries} {spent}");
        let ran = ResidentWorker::with_routers(&env.ctx.app, None).sweep_once();
        assert_eq!(ran, reason == "retry", "{stored} {retries} {spent}");
        shutdown.store(true, Ordering::SeqCst);
    }
}

/// A task waiting with no retry left, with `params` stored as they are.
fn out_of_retries(env: &Env, params: Option<&str>) -> String {
    let db = &env.ctx.app.db;
    let store = TaskStore::new(db);
    let id = store.create("react", "比较两种方案", "api", "", 0, None, &now()).unwrap().id;
    if let Some(json) = params {
        TaskRunParams::new(db).save(&id, "hash", json, &now()).unwrap();
    }
    let lease = store.start(&id, "w1", 60, &now()).unwrap().lease();
    store.wait(&id, lease.as_ref(), "稍后重试", &now()).unwrap();
    id
}

/// The way on the contract gives for each reason, tried over HTTP.
#[test]
fn pausing_and_resuming_continues_a_task_only_when_it_can_run() {
    let good = RunParams::from_create_body(&json!({"title": "比较两种方案"}))
        .unwrap()
        .to_canonical_json()
        .unwrap();
    let cases = [
        (Some(good.as_str()), "retries_exhausted"),
        (Some("{"), "not_runnable"),
        (None, "not_runnable"),
    ];
    for (params, reason) in cases {
        let env = env();
        let id = out_of_retries(&env, params);
        let (addr, shutdown) = start(&env, Some("tok-123".into()), 1000);
        // Only the list: the detail of a task with broken parameters fails.
        let (_, all) = call(addr, "GET", "/v1/tasks", "");
        assert_eq!(all["tasks"][0]["waiting_reason"], reason, "{params:?}");
        let post = |action: &str| call(addr, "POST", &format!("/v1/tasks/{id}/{action}"), "{}");
        assert_conflict(post("resume"), "resume a waiting task");
        assert_eq!(post("pause").0, 200, "{params:?}");
        assert_eq!(post("resume").0, 200, "{params:?}");
        let ran = ResidentWorker::with_routers(&env.ctx.app, None).sweep_once();
        assert_eq!(ran, reason == "retries_exhausted", "{params:?}");
        shutdown.store(true, Ordering::SeqCst);
    }
}

/// A store that cannot be read says nothing about the task.
#[test]
fn a_store_that_cannot_be_read_is_an_error_not_a_reason() {
    let env = env();
    let id = out_of_retries(&env, None);
    let db = &env.ctx.app.db;
    let task = TaskStore::new(db).get(&id).unwrap().unwrap();
    assert_eq!(wait_reason(db, &task).unwrap(), WaitReason::NotRunnable);
    db.conn().execute_batch("ALTER TABLE task_run_params RENAME TO put_away").unwrap();
    assert!(wait_reason(db, &task).is_err());
}
