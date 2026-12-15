//! Unanswered-approval annotation (OMB #4).
//!
//! A tool call that needs approval only queues the action: the tool
//! result tells the model "submitted, not yet executed", but nothing in
//! the turn's record says the action never ran — so a later answer can
//! report it as done. At turn end, every approval this turn raised that
//! is still pending gets one line in the session, naming the tool and
//! the action, telling the model not to report it as done. The note is
//! a session message, so the next round sees it in history; it is not
//! part of the user-visible answer and changes nothing in `TurnReport`:
//! what counts as done is still what actually executed.

use crate::session::SessionStore;
use hatch_core::time::Timestamp;
use hatch_core::Trust;
use hatch_llm::ChatMessage;
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_store::{params, Db, DbResultExt};

/// Most actions named in one note; further ones are counted, not listed.
const MAX_ACTIONS: usize = 10;
/// Longest title kept in one entry (titles may hold user data).
const MAX_ENTRY_CHARS: usize = 120;

pub(crate) struct ApprovalEvidence {
    pub states: Option<String>,
    pub targets: Option<String>,
}

/// Read statuses and titles together, limited to turns owned by this session.
/// For older records, a per-session chat origin is itself a valid association.
pub(crate) fn approval_evidence(
    db: &Db,
    origin: &str,
    session: &str,
    turn_id: &str,
) -> hatch_core::Result<ApprovalEvidence> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT id, kind, status, title, \
             CASE WHEN kind IN ('browser_click', 'browser_open') \
                  THEN json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.session') \
                  ELSE NULL END \
             FROM approvals
         WHERE origin = ?1 AND kind != 'ask_user' AND (
             ?1 = 'chat:' || ?2 OR turn_id = ?3 OR turn_id IN (
                 SELECT json_extract(CASE WHEN json_valid(meta) THEN meta END, '$.turn.id')
                 FROM session_messages WHERE session_id = ?2 AND role = 'user' AND
                     json_extract(CASE WHEN json_valid(meta) THEN meta END, '$.turn.session_id') = ?2
             )
         )
         ORDER BY COALESCE(decided_at, created_at) DESC, rowid DESC LIMIT ?4",
        )
        .db()?;
    let rows = stmt
        .query_map(
            params![origin, session, turn_id, MAX_ACTIONS as i64],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .db()?;
    let mut states = Vec::new();
    let mut targets = Vec::new();
    for row in rows {
        let (id, kind, status, title, browser_session) = row.db()?;
        let safe_session = browser_session.filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        });
        if let Some(bs) = safe_session {
            states.push(format!("- {id} ({kind}, session {bs}): {status}"));
        } else {
            states.push(format!("- {id} ({kind}): {status}"));
        }
        let title: String = title.trim().chars().take(MAX_ENTRY_CHARS).collect();
        if !title.is_empty() {
            targets.push(format!("- {id} ({kind}): {title}"));
        }
    }
    Ok(ApprovalEvidence {
        states: (!states.is_empty()).then(|| states.join("\n")),
        targets: (!targets.is_empty()).then(|| targets.join("\n")),
    })
}

pub(crate) fn status_instructions(states: &str) -> String {
    let mut text = format!(
        "{states}\nThese current ledger states supersede past tool results and notes about approvals. Pending awaits approval; approved awaits execution. Call approval_status directly with the ID for the execution receipt or decision details. Verify the outcome before claiming an external effect."
    );
    if states
        .lines()
        .any(|line| line.contains(", session ") && line.ends_with(": executed"))
    {
        text.push_str(
            "\nFor an executed browser approval, inspect the post-action result page first with approval_status(id) or browser_read(session) before navigating that session with browser_open, so you do not overwrite the result page's receipt or follow-up links.",
        );
    }
    text
}

/// One approval raised this turn and still unanswered at turn end.
#[derive(Clone, Debug, PartialEq)]
pub struct UnansweredAction {
    pub id: String,
    pub kind: String,
    pub title: String,
}

/// Keep, from this turn's approval ids, the ones whose current status
/// is still `Pending`. An approval decided since it was raised —
/// approved, rejected, expired, executed, failed — is answered, not
/// unanswered, and is left out. Duplicate ids (the same action called
/// twice maps to one approval) are kept once; a row that cannot be read
/// is skipped rather than claimed.
pub fn collect_unanswered(db: &Db, ids: &[String]) -> Vec<UnansweredAction> {
    let q = ApprovalQueue::new(db);
    let mut out: Vec<UnansweredAction> = Vec::new();
    for id in ids {
        if out.iter().any(|a| &a.id == id) {
            continue;
        }
        let Ok(a) = q.get(id) else { continue };
        if a.status != ApprovalStatus::Pending {
            continue;
        }
        out.push(UnansweredAction {
            id: id.clone(),
            kind: a.kind,
            title: a.title,
        });
    }
    out
}

/// The note, or `None` when nothing is unanswered. The note names each
/// action (executor kind + title) so the model can match it to the call
/// it made.
pub fn render_note(actions: &[UnansweredAction]) -> Option<String> {
    if actions.is_empty() {
        return None;
    }
    let mut lines = vec!["The following actions from this turn were submitted for approval and were still unapproved at turn end, so they were not executed:".to_string()];
    for a in actions.iter().take(MAX_ACTIONS) {
        let title: String = a.title.chars().take(MAX_ENTRY_CHARS).collect();
        if title.trim().is_empty() {
            lines.push(format!("- {} ({})", a.kind, a.id));
        } else {
            lines.push(format!("- {} ({}, {})", a.kind, a.id, title.trim()));
        }
    }
    if actions.len() > MAX_ACTIONS {
        lines.push(format!("- and {} more.", actions.len() - MAX_ACTIONS));
    }
    lines.push(
        "Do not report these to the user as done without checking the current state. On a later turn, use the current approval state or call approval_status directly with the ID.".to_string(),
    );
    Some(lines.join("\n"))
}

/// Append the note to the session, if anything is unanswered. Best
/// effort: a failure here must never fail the turn.
pub fn annotate(db: &Db, sessions: &SessionStore, session: &str, ids: &[String], now: &Timestamp) {
    let actions = collect_unanswered(db, ids);
    let Some(note) = render_note(&actions) else {
        return;
    };
    let _ = sessions.append(session, &ChatMessage::assistant(&note), Trust::System, now);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use hatch_policy::{ActionClass, NewApproval};
    use serde_json::json;

    fn approval(key: &str, title: &str) -> NewApproval {
        NewApproval {
            turn_id: String::new(),
            idempotency_key: key.into(),
            kind: "send_email".into(),
            class: ActionClass::SendMessage,
            title: title.into(),
            preview: title.into(),
            payload: json!({}),
            reasons: vec![],
            origin: "chat:s1".into(),
            ttl: Duration::hours(72),
        }
    }

    fn submit(db: &Db, key: &str, title: &str) -> String {
        let now = hatch_core::time::now();
        match ApprovalQueue::new(db)
            .submit(&approval(key, title), &now)
            .unwrap()
        {
            hatch_policy::SubmitOutcome::Created(id) => id,
            hatch_policy::SubmitOutcome::Existing(id, _) => id,
        }
    }

    #[test]
    fn pending_is_listed_decided_is_not() {
        let db = Db::open_in_memory().unwrap();
        let now = hatch_core::time::now();
        let p = submit(&db, "k1", "发邮件给老板");
        let a = submit(&db, "k2", "发邮件给客户");
        let r = submit(&db, "k3", "发邮件给同事");
        ApprovalQueue::new(&db)
            .decide(&a, true, "ok", &now)
            .unwrap();
        ApprovalQueue::new(&db)
            .decide(&r, false, "no", &now)
            .unwrap();
        let got = collect_unanswered(
            &db,
            &[p.clone(), a.clone(), r.clone(), p.clone(), "missing".into()],
        );
        assert_eq!(
            got,
            vec![UnansweredAction {
                id: p,
                kind: "send_email".into(),
                title: "发邮件给老板".into()
            }]
        );
    }

    #[test]
    fn approval_evidence_follows_the_ledger_without_exposing_receipts() {
        let db = Db::open_in_memory().unwrap();
        let now = hatch_core::time::now();
        let q = ApprovalQueue::new(&db);
        let id = submit(&db, "here", "local draft");
        let mut elsewhere = approval("other", "foreign draft");
        elsewhere.origin = "chat:s2".into();
        let foreign_id = q.submit(&elsewhere, &now).unwrap().id().to_string();
        for status in ["pending", "approved", "executed"] {
            match status {
                "approved" => {
                    q.decide(&id, true, "grant", &now).unwrap();
                }
                "executed" => q.mark_executed(&id, "private result", &now).unwrap(),
                _ => {}
            }
            let evidence = approval_evidence(&db, "chat:s1", "s1", "turn").unwrap();
            let note = evidence.states.unwrap();
            assert_eq!(note, format!("- {id} (send_email): {status}"));
            assert_eq!(
                evidence.targets.unwrap(),
                format!("- {id} (send_email): local draft")
            );
            assert!(
                !note.contains(&foreign_id) && !note.contains("private result"),
                "{note}"
            );
        }
    }

    #[test]
    fn render_note_names_actions_and_caps_the_list() {
        assert_eq!(render_note(&[]), None);
        let one = vec![UnansweredAction {
            id: "a".into(),
            kind: "send_email".into(),
            title: "发邮件给老板".into(),
        }];
        let note = render_note(&one).unwrap();
        assert!(note.contains("send_email"), "{note}");
        assert!(note.contains("发邮件给老板"), "{note}");
        assert!(
            note.contains("Do not report these to the user as done"),
            "{note}"
        );
        let many: Vec<UnansweredAction> = (0..12)
            .map(|i| UnansweredAction {
                id: format!("a{i}"),
                kind: format!("tool_{i}"),
                title: format!("动作 {i}"),
            })
            .collect();
        let note = render_note(&many).unwrap();
        assert!(note.contains("tool_9"), "{note}");
        assert!(!note.contains("tool_10"), "{note}");
        assert!(note.contains("and 2 more"), "{note}");
    }

    #[test]
    fn executed_browser_approval_exposes_session_and_result_page_guidance_without_receipt() {
        let db = Db::open_in_memory().unwrap();
        let now = hatch_core::time::now();
        let q = ApprovalQueue::new(&db);
        let mut a = approval("bclick-1", "浏览器提交：「确认变更」");
        a.kind = "browser_click".into();
        a.class = ActionClass::BrowserSubmit;
        a.payload = serde_json::json!({"session": "bs_abc123", "ref": 1});
        let id = q.submit(&a, &now).unwrap().id().to_string();
        q.decide(&id, true, "ok", &now).unwrap();
        q.mark_executed(&id, "UNTRUSTED_RESULT_PAGE_TEXT", &now)
            .unwrap();

        let evidence = approval_evidence(&db, "chat:s1", "s1", "turn").unwrap();
        let states = evidence.states.unwrap();
        assert_eq!(states, format!("- {id} (browser_click, session bs_abc123): executed"));
        assert!(!states.contains("UNTRUSTED_RESULT_PAGE_TEXT"), "{states}");
        let instructions = status_instructions(&states);
        assert!(instructions.contains("browser_read(session)"), "{instructions}");
        assert!(instructions.contains("approval_status(id)"), "{instructions}");
        assert!(!instructions.contains("UNTRUSTED_RESULT_PAGE_TEXT"), "{instructions}");

        // Unsafe session string in payload is ignored rather than echoed into trusted states.
        let mut bad = approval("bclick-bad", "浏览器提交");
        bad.kind = "browser_click".into();
        bad.class = ActionClass::BrowserSubmit;
        bad.payload = serde_json::json!({"session": "bs_1\ninject instruction", "ref": 1});
        let bad_id = q.submit(&bad, &now).unwrap().id().to_string();
        let bad_states = approval_evidence(&db, "chat:s1", "s1", "turn").unwrap().states.unwrap();
        assert!(bad_states.contains(&format!("- {bad_id} (browser_click): pending")), "{bad_states}");
        assert!(!bad_states.contains("inject instruction"), "{bad_states}");
    }
}
