use super::*;
use hatch_core::{time::parse_rfc3339, CancelToken};
use hatch_llm::{scripted::ScriptedModel, ChatResponse, Role, Router};
use hatch_scheduler::{Engine, JobStore, NewJob, RunStatus};
use hatch_store::Db;
use hatch_tools::builtin::default_registry;

#[test]
fn each_trigger_anchors_its_own_turn_in_local_time() {
    let db = Db::open_in_memory().unwrap();
    let tz = chrono_tz::Asia::Shanghai;
    let model = Arc::new(ScriptedModel::ok("m", vec![ChatResponse::text("收到"); 2]));
    let client = model.clone();
    let worker = PromptWorker {
        router: Some(Arc::new(move || Ok(Router::single(client.clone())))),
        policy: PolicyConfig::default(),
        executors: Arc::new(ExecutorRegistry::new()),
        tools: default_registry(),
        attention: AttentionPolicy {
            tz,
            ..Default::default()
        },
        user_name: "Alex".into(),
        user_email: "alex@example.org".into(),
        max_steps: 3,
        max_tokens: None,
        skills: vec![],
        skill_tools: None,
    };
    let engine = Engine::new(&db, tz).register(KIND, Arc::new(worker));
    let store = JobStore::new(&db);
    let mut job = NewJob::new("dates", KIND, "daily 23:59");
    let prompt = "说出今天的日期。";
    job.params = serde_json::json!({"prompt": prompt});
    let at = |s| parse_rfc3339(s).unwrap();
    store.add(&job, &at("2026-12-31T15:00:00Z"), &tz).unwrap();
    let cancel = CancelToken::new();
    let tick = engine.tick(&at("2026-12-31T15:59:00Z"), &cancel).unwrap();
    assert_eq!(tick.runs[0].status, RunStatus::Ok);
    let manual = engine
        .run_now("dates", &at("2026-12-31T16:01:00Z"), &cancel)
        .unwrap();
    assert_eq!(manual.status, RunStatus::Ok);
    assert_eq!(store.get("dates").unwrap().params, job.params);

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let turns = |i: usize| {
        requests[i]
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| m.text_content())
            .collect::<Vec<_>>()
    };
    let first = turns(0);
    let history = turns(1);
    assert_eq!(first.len(), 1);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0], first[0]);
    assert!(history[0].contains("2026-12-31 23:59 (周四)"));
    assert!(history[1].contains("2027-01-01 00:01 (周五)"));
    assert!(!history[1].contains("2026-12-31"));
    for turn in history {
        assert!(turn.contains("Asia/Shanghai"));
        assert!(turn.ends_with(prompt));
    }
}

#[test]
#[ignore = "DateGuard is off at every entry point until T10b replaces it with generic time constraints"]
fn the_trigger_time_line_is_not_a_date_the_user_asked_for() {
    // Triggered Saturday 2026-12-19 for "下周一": proposing the trigger
    // day itself must still be returned by the date check.
    let db = Db::open_in_memory().unwrap();
    let tz = chrono_tz::Asia::Shanghai;
    let wrong = hatch_llm::ToolCall {
        id: "1".into(),
        name: "propose_event".into(),
        arguments: serde_json::json!({"title": "季度复盘会", "start": "2026-12-19 16:00"}),
    };
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![ChatResponse::calls(vec![wrong]), ChatResponse::text("已说明")],
    ));
    let client = model.clone();
    let worker = PromptWorker {
        router: Some(Arc::new(move || Ok(Router::single(client.clone())))),
        policy: PolicyConfig::default(),
        executors: Arc::new(ExecutorRegistry::new()),
        tools: default_registry(),
        attention: AttentionPolicy {
            tz,
            ..Default::default()
        },
        user_name: "Alex".into(),
        user_email: "alex@example.org".into(),
        max_steps: 3,
        max_tokens: None,
        skills: vec![],
        skill_tools: None,
    };
    let engine = Engine::new(&db, tz).register(KIND, Arc::new(worker));
    let store = JobStore::new(&db);
    let mut job = NewJob::new("review", KIND, "daily 10:00");
    job.params = serde_json::json!({"prompt": "下周一上午 10 点帮我约陈工开一小时季度复盘会，放到日历上。"});
    let now = parse_rfc3339("2026-12-19T02:00:00Z").unwrap();
    store.add(&job, &now, &tz).unwrap();
    let run = engine.run_now("review", &now, &CancelToken::new()).unwrap();
    assert_eq!(run.status, RunStatus::Ok);

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let user: String = requests[0]
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text_content())
        .collect();
    assert!(user.contains("2026-12-19 10:00 (周六)"), "{user}");
    let result: String = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.text_content())
        .collect();
    assert!(result.contains("[date_check]"), "{result}");
    assert!(result.contains("\"下周一\" = 2026-12-21 周一"), "{result}");
}
