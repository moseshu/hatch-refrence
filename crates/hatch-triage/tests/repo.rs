//! Triage runs belong to the mailbox they read.

use hatch_core::time::parse_rfc3339;
use hatch_store::Db;
use hatch_triage::repo::{finish_run, last_receipt, start_run};

fn run(db: &Db, id: &str, account: &str, at: &str, receipt: &str) {
    let at = parse_rfc3339(at).unwrap();
    start_run(db, id, account, &at).unwrap();
    finish_run(db, id, "done", receipt, &at).unwrap();
}

#[test]
fn a_receipt_is_read_only_for_its_own_mailbox() {
    let db = Db::open_in_memory().unwrap();
    run(&db, "r1", "alex@corp.example", "2026-11-03T01:00:00Z", "first");
    run(&db, "r2", "other@corp.example", "2026-11-03T02:00:00Z", "second");

    // The later run over another mailbox does not stand in for this one.
    assert_eq!(last_receipt(&db, "Alex@corp.example").unwrap().as_deref(), Some("first"));
    assert_eq!(last_receipt(&db, "other@corp.example").unwrap().as_deref(), Some("second"));
    assert_eq!(last_receipt(&db, "nobody@corp.example").unwrap(), None);
}
