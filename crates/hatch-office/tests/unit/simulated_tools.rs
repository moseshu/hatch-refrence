use super::*;
use hatch_connectors::{MailRepo, ParsedMail};
use hatch_core::time::now;
use serde_json::json;

const ALEX: &str = "alex@corp.example";

fn ctx(db: &Db) -> ToolContext<'_> {
    ToolContext {
        db,
        now: now(),
        tz: chrono_tz::UTC,
        user_email: ALEX.into(),
        user_name: String::new(),
        origin: "chat:1".into(),
        turn_id: String::new(),
        tainted: false,
        call_id: "c1".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    }
}

fn received(db: &Db, account: &str, subject: &str) {
    let mail = ParsedMail {
        uid: None,
        message_id: format!("<{subject}@x>"),
        from_addr: "li@corp.example".into(),
        from_name: String::new(),
        to: vec![account.into()],
        subject: subject.into(),
        sent_at: Some(now()),
        body: "预算".into(),
    };
    MailRepo::new(db).store(account, &mail, &now()).unwrap();
}

/// A fixture world's tools read and remember in its own data only.
#[test]
fn a_made_up_world_and_the_users_data_never_meet() {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let data = db.sandbox("t1").unwrap();
    received(&db, ALEX, "真实预算");
    received(&data, ALEX, "虚构预算");
    hatch_memory::MemoryStore::new(&db)
        .add(&hatch_memory::NewClaim::stated("user", "喜欢喝绿茶", "chat"), &now())
        .unwrap();
    let reg = simulated_registry(&data);
    assert!(reg.names().iter().all(|n| !n.starts_with("schedule")), "{:?}", reg.names());
    let run = |tool: &str, args: Value| reg.get(tool).unwrap().call(&args, &ctx(&db)).unwrap().content;
    let mail = run("mail_search", json!({"query": "预算"}));
    assert!(mail.contains("虚构预算") && !mail.contains("真实预算"), "{mail}");
    assert!(!run("memory_search", json!({"query": "绿茶"})).contains("喜欢喝绿茶"));
}
