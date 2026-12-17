use super::*;

#[test]
fn readback_identifiers_survive_receipt_redaction() {
    let db = Db::open_in_memory().unwrap();
    let ledger = ActionLedger::new(&db);
    let now = hatch_core::time::now();
    for (key, kind, receipt, expected) in [
        (
            "mail", "send_email",
            "sent 4111111111111111 to user@corp.example",
            "sent 4111111111111111 to user@corp.example",
        ),
        (
            "smtp", "send_email",
            "sent <a4111111111111111b@corp.example> to user@corp.example",
            "sent <a4111111111111111b@corp.example> to user@corp.example",
        ),
        (
            "calendar", "create_google_event",
            "event 4111111111111111 created (card4111111111111111)",
            "event 4111111111111111 created (card[REDACTED:bank_card])",
        ),
        (
            "job", "create_job",
            "定时任务已创建：周报（job_4111111111111111，每周一）",
            "定时任务已创建：周报（job_4111111111111111，每周一）",
        ),
        (
            "credential", "send_email",
            "sent sk-abcdefghijklmnopqrstuv to user@corp.example",
            "sent [REDACTED:api_key] to user@corp.example",
        ),
        (
            "output", "exec_command",
            "sent 4111111111111111 to user@corp.example",
            "sent [REDACTED:bank_card] to user@corp.example",
        ),
    ] {
        assert_eq!(ledger.begin(key, kind, &now).unwrap(), LedgerState::Fresh);
        ledger.complete(key, receipt, &now).unwrap();
        assert_eq!(ledger.result(key).unwrap().as_deref(), Some(expected));
        assert_eq!(
            ledger.begin(key, kind, &now).unwrap(),
            LedgerState::AlreadyDone(expected.into())
        );
    }
}

#[test]
fn exactly_once_semantics() {
    let db = Db::open_in_memory().unwrap();
    let l = ActionLedger::new(&db);
    let now = hatch_core::time::now();
    assert_eq!(l.begin("k", "send_email", &now).unwrap(), LedgerState::Fresh);
    // Crash before complete(): a second attempt must not resend.
    assert_eq!(l.begin("k", "send_email", &now).unwrap(), LedgerState::InProgress);
    l.complete("k", "message-id <x@y>", &now).unwrap();
    assert_eq!(l.begin("k", "send_email", &now).unwrap(), LedgerState::AlreadyDone("message-id <x@y>".into()));
    // Definite failure allows retry.
    assert_eq!(l.begin("f", "send_email", &now).unwrap(), LedgerState::Fresh);
    l.fail("f", "SMTP 550", &now).unwrap();
    assert_eq!(l.begin("f", "send_email", &now).unwrap(), LedgerState::Fresh);
    assert_eq!(l.status("f").unwrap().as_deref(), Some("in_progress"));
}
