use super::*;
use hatch_core::time::parse_rfc3339;
use hatch_core::CancelToken;
use hatch_policy::{ActionClass, ApprovalQueue, NewApproval};
use hatch_scheduler::{Engine, JobStore, NewJob, RunStatus};
use hatch_store::Db;
use std::sync::Arc;

fn brief(db: &Db, sources: facts::FactSources) -> String {
    let now = parse_rfc3339("2026-11-03T00:30:00Z").unwrap();
    let worker =
        BriefWorker { router: None, attention: AttentionPolicy::default(), user_name: "Alex".into(), sources };
    let engine = Engine::new(db, chrono_tz::UTC).register(KIND, Arc::new(worker));
    JobStore::new(db).add(&NewJob::new("brief", KIND, "daily 08:30"), &now, &chrono_tz::UTC).unwrap();
    assert_eq!(engine.run_now("brief", &now, &CancelToken::new()).unwrap().status, RunStatus::Ok);
    BriefStore::new(db).latest(None).unwrap().unwrap().content
}

/// On its own the assistant knows what waits for the user, and says that it
/// read no account.
#[test]
fn without_sources_the_brief_covers_its_own_records_and_says_so() {
    let db = Db::open_in_memory().unwrap();
    let approval = NewApproval {
        turn_id: String::new(),
        idempotency_key: "k".into(),
        kind: "noop".into(),
        class: ActionClass::WriteFile,
        title: "更新报价单".into(),
        preview: "p".into(),
        payload: serde_json::json!({}),
        reasons: vec![],
        origin: "test".into(),
        ttl: chrono::Duration::hours(72),
    };
    ApprovalQueue::new(&db).submit(&approval, &parse_rfc3339("2026-11-03T00:00:00Z").unwrap()).unwrap();
    let text = brief(&db, vec![]);
    assert!(text.contains("共 1 条事实：待审批 1。") && text.contains("更新报价单"), "{text}");
    assert!(text.contains("没有读取 MCP 连接器里的内容"), "{text}");
}

/// A source's facts and gaps appear under the names it gives them.
#[test]
fn a_source_adds_its_own_facts_and_gaps() {
    struct Tides;
    impl facts::FactSource for Tides {
        fn gather(
            &self,
            _: &Db,
            _: &hatch_core::time::Timestamp,
            _: &chrono_tz::Tz,
            out: &mut facts::Gathered,
        ) -> Result<()> {
            out.push("tide", "潮汐", "高潮 14:20".into(), "tide:1".into());
            out.gaps.push("潮汐：缺少夜间数据".into());
            Ok(())
        }
    }
    let text = brief(&Db::open_in_memory().unwrap(), vec![Arc::new(Tides)]);
    assert!(text.contains("潮汐 1") && text.contains("[潮汐] 高潮 14:20"), "{text}");
    assert!(text.contains("缺少夜间数据") && !text.contains("MCP 连接器"), "{text}");
}
