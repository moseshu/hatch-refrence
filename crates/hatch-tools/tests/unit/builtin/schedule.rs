use super::*;
use hatch_core::time::now as now_ts;
use hatch_store::Db;

fn ctx<'a>(db: &'a Db) -> ToolContext<'a> {
    ToolContext {
        turn_id: String::new(),
        db,
        now: now_ts(),
        tz: "Asia/Shanghai".parse().unwrap(),
        user_email: "me@example.com".into(),
        user_name: "Tester".into(),
        origin: "test".into(),
        tainted: false,
        call_id: "c1".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    }
}

#[test]
fn create_validates_schedule_and_prompt() {
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let tool = ScheduleCreate;
    // Bad schedule never reaches the queue.
    assert!(tool
        .to_approval(&json!({"schedule": "hourly", "prompt": "x"}), &ctx)
        .is_err());
    // agent_prompt needs a prompt.
    assert!(tool
        .to_approval(&json!({"schedule": "daily 08:30"}), &ctx)
        .is_err());
    // Worker kinds may omit the prompt.
    let a = tool
        .to_approval(
            &json!({"schedule": "daily 08:30", "kind": "daily_brief", "name": "brief-1"}),
            &ctx,
        )
        .unwrap()
        .unwrap();
    assert_eq!(a.kind, "create_job");
    assert_eq!(a.class, ActionClass::WriteSchedule);
    let p: CreateJobPayload = serde_json::from_value(a.payload.clone()).unwrap();
    assert_eq!(p.name, "brief-1");
    assert_eq!(p.tz, "Asia/Shanghai");
    assert!(a.preview.contains("授权范围: 空"));
    // Default kind is agent_prompt; name is derived when omitted.
    let a = tool
        .to_approval(
            &json!({"schedule": "every 30m", "prompt": "检查一下"}),
            &ctx,
        )
        .unwrap()
        .unwrap();
    let p: CreateJobPayload = serde_json::from_value(a.payload).unwrap();
    assert_eq!(p.kind, PROMPT_KIND);
    assert!(p.name.starts_with("sched_"), "{}", p.name);
    assert!(p.recurring);
}

#[test]
fn delete_approval_binds_job_id_at_approval_time() {
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let tz: chrono_tz::Tz = "Asia/Shanghai".parse().unwrap();
    let mut job = hatch_scheduler::NewJob::new("remind", PROMPT_KIND, "daily 09:00");
    job.params = json!({"prompt": "提醒我喝水"});
    let created = JobStore::new(&db).add(&job, &ctx.now, &tz).unwrap();

    // By name and by id, the payload binds the same job id.
    for given in [created.name.as_str(), created.id.as_str()] {
        let a = ScheduleDelete
            .to_approval(&json!({"job": given}), &ctx)
            .unwrap()
            .unwrap();
        let p: DeleteJobPayload = serde_json::from_value(a.payload).unwrap();
        assert_eq!(p.job_id, created.id, "given {given}");
        assert_eq!(p.job, "remind");
        assert!(a.preview.contains(&created.id), "{}", a.preview);
    }
    // A missing job keeps the "批准后将报错" preview but binds
    // no id, so execution cannot delete by bare name.
    let a = ScheduleDelete
        .to_approval(&json!({"job": "ghost"}), &ctx)
        .unwrap()
        .unwrap();
    let p: DeleteJobPayload = serde_json::from_value(a.payload).unwrap();
    assert_eq!(p.job_id, "");
    assert_eq!(p.job, "ghost");
    assert!(a.preview.contains("批准后将报错"), "{}", a.preview);
}

#[test]
fn list_renders_jobs_and_delete_preview_names_the_job() {
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let tz: chrono_tz::Tz = "Asia/Shanghai".parse().unwrap();
    let mut job = hatch_scheduler::NewJob::new("remind", PROMPT_KIND, "daily 09:00");
    job.params = json!({"prompt": "提醒我喝水"});
    let created = JobStore::new(&db).add(&job, &ctx.now, &tz).unwrap();

    let out = ScheduleList.call(&json!({}), &ctx).unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["jobs"][0]["id"], created.id);
    assert_eq!(v["jobs"][0]["summary"], "提醒我喝水");
    assert!(v["jobs"][0]["next_run_at"].is_string());

    let a = ScheduleDelete
        .to_approval(&json!({"job": created.id}), &ctx)
        .unwrap()
        .unwrap();
    assert_eq!(a.kind, "delete_job");
    assert_eq!(a.class, ActionClass::DeleteData);
    assert!(a.preview.contains("remind"), "{}", a.preview);
}
