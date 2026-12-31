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
use hatch_policy::{ActionEffect, ApprovalQueue, ApprovalStatus, ExecutionRecord, LedgerAttempt};
use hatch_store::{params, Db, DbResultExt};

/// Most actions named in one note; further ones are counted, not listed.
const MAX_ACTIONS: usize = 10;
/// Longest title kept in one entry (titles may hold user data).
const MAX_ENTRY_CHARS: usize = 120;

pub(crate) struct ApprovalEvidence {
    pub states: Option<String>,
    pub targets: Option<String>,
    failed: bool,
    unknown: bool,
    pending: bool,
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
                  ELSE NULL END, \
             (SELECT l.status FROM action_ledger l WHERE l.idempotency_key = approvals.idempotency_key) \
             FROM approvals
         WHERE (origin IN (?1, ?5) OR substr(origin, 1, length(?5) + 5) = ?5 || '#run:') \
             AND kind != 'ask_user' AND (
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
            // Earlier runs of a recurring origin share its conversation.
            params![
                origin,
                session,
                turn_id,
                MAX_ACTIONS as i64,
                hatch_core::ids::origin_base(origin)
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .db()?;
    let mut states = Vec::new();
    let mut targets = Vec::new();
    let (mut failed, mut unknown, mut pending) = (false, false, false);
    for row in rows {
        let (id, kind, status, title, browser_session, ledger) = row.db()?;
        // An error reply and an uncertain side effect can coexist. Keep
        // both facts, and derive guidance before formatting the ledger.
        let state = ApprovalStatus::parse(&status)?;
        let ledger = ledger.as_deref();
        let status = match hatch_policy::execution_record_of(state, ledger) {
            ExecutionRecord::Unrecorded(LedgerAttempt::ReportedError)
            | ExecutionRecord::Settled(ActionEffect::Uncertain)
                if ledger == Some(hatch_policy::ledger::REPORTED_ERROR)
                    && state != ApprovalStatus::NeedsReview =>
            {
                failed = true;
                "past attempt: executor reported failure, external effect uncertain"
            }
            ExecutionRecord::Settled(ActionEffect::Uncertain)
            | ExecutionRecord::Unrecorded(LedgerAttempt::Started) => {
                unknown = true;
                "outcome unknown, reconcile this operation first"
            }
            ExecutionRecord::Unrecorded(LedgerAttempt::Succeeded) => {
                "execution recorded, approval update missing"
            }
            _ => {
                pending |= state == ApprovalStatus::Pending;
                state.as_str()
            }
        };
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
        failed,
        unknown,
        pending,
        states: (!states.is_empty()).then(|| states.join("\n")),
        targets: (!targets.is_empty()).then(|| targets.join("\n")),
    })
}

impl ApprovalEvidence {
    /// A fresh ledger lookup can still describe an old attempt. Keep this
    /// distinction on follow-ups and in the no-tools final report alike.
    pub(crate) fn report_states(&self) -> Option<String> {
        let mut states = self.states.clone()?;
        if self.failed || self.unknown {
            states.push_str("\nFor uncertain writes, describe the attempt in the past tense. A stored error is not a live service check or a prediction of the next attempt. \
                Without independent confirmation, say ‘I could not verify the outcome’ in the user’s language. For a missing receipt say ‘I did not receive a receipt’ (未取得回执). Avoid ‘no receipt’ or claims about what was never issued. \
                Before recommending resubmission, first verify the original had no effect or that repetition is safe. If unresolved, recommend checking the original first. Service recovery and permission alone cannot rule out duplicates. Keep the requested format.");
        }
        Some(states)
    }
}

pub(crate) fn status_instructions(evidence: &ApprovalEvidence, retry_requested: bool) -> Option<String> {
    let states = evidence.states.as_deref()?;
    let mut text = evidence.report_states()?;
    text.push_str("\nThese ledger states supersede older approval states. Pending awaits approval; approved awaits execution. Use approval_status(id) for recorded receipt or decision details. Verify the outcome before claiming an external effect.");
    if evidence.failed {
        text.push_str("\nA write that reported failure has already been attempted. Report the blocker and continue independent work. The ledger already records this attempt. Do not copy it into long-term memory unless the user requested that. A status lookup, urgency, switching tools or adding corrects_approval does not authorize another attempt.");
        if retry_requested {
            text.push_str(" Only propose a retry of the specific action the user explicitly asked to repeat, within their attempt limit and normal approval rules.");
        } else {
            text.push_str(" Stop that operation. Do not search for, call or queue a retry. Correct only genuinely changed inputs.");
        }
    }
    if evidence.unknown {
        text.push_str("\nFor an unknown outcome, do not repeat the write. Reconcile its effect first.");
    }
    if evidence.pending {
        text.push_str("\nThe pending entry already requests approval. Do not ask again in chat or via ask_user. Independent clarifications are still allowed.");
    }
    if states
        .lines()
        .any(|line| line.contains(", session ") && line.ends_with(": executed"))
    {
        text.push_str(
            "\nFor an executed browser approval, inspect the post-action result page first with approval_status(id) or browser_read(session) before navigating that session with browser_open, so you do not overwrite the result page's receipt or follow-up links.",
        );
    }
    Some(text)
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
        "Do not report these to the user as done without checking the current state. On a later turn, use the current approval state or call approval_status directly with the ID. Being urged to go ahead is not their approval: do not propose the same action again through another tool.".to_string(),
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

/// A request for another proposal still goes through all approval checks.
/// Do not infer it from an earlier turn, a tool error, or a model argument.
pub(crate) fn retry_requested(request: &str) -> bool {
    let lower = request.to_lowercase().replace('’', "'");
    let negative = [
        "do not", "don't", "never", "no retry", "no more", "not to ", "not retry", "not again", "without ", "avoid ",
        "不要", "别再", "不允许", "禁止再", "不得", "禁止", "不再", "无需", "不许", "不能", "不用", "请勿", "别重试",
    ];
    let repeat = [
        "retry", "resubmit", "resend", "try again", "once more", "another attempt",
        "do it again", "submit again", "submit it again", "send again", "send it again",
    ];
    let chinese = ["重试", "再试", "重新提交", "重新发送", "再提交", "再发一次", "再来一次"];
    lower.split(['.', '!', '?', ';', '\n', '。', '！', '？', '；']).any(|part| {
        let words = part.replace([',', ':'], " ").split_whitespace().collect::<Vec<_>>().join(" ");
        if negative.iter().any(|s| words.contains(s)) {
            return false;
        }
        // A mention of a policy or an existing retry is not a request.
        let phrase = format!(" {words} ");
        if [" retry policy ", " retry status ", " retry limit ", " pending retry ", "重试状态", "重试策略"]
            .iter().any(|s| phrase.contains(s)) {
            return false;
        }
        repeat.iter().any(|s| phrase.contains(&format!(" {s} ")))
            || chinese.iter().any(|s| words.contains(s))
    })
}

fn approval_question(args: &serde_json::Value) -> Option<String> {
    let text = format!("{} {}", args["question"].as_str()?, args["options"]).to_lowercase();
    ["approve", "authorize", "批准", "授权", "同意", "通过审批"]
        .iter()
        .any(|s| text.contains(s))
        .then_some(text)
}

fn about_retry(text: &str) -> bool {
    ["retry", "try again", "resubmit", "重试", "重新提交"]
        .iter()
        .any(|s| text.contains(s))
}

pub(crate) fn asks_to_approve_retry(args: &serde_json::Value) -> bool {
    approval_question(args).is_some_and(|s| about_retry(&s))
}

/// Leave independent choices available while an approval is pending.
pub(crate) fn asks_for_approval(args: &serde_json::Value, pending: &[hatch_policy::Approval]) -> bool {
    let Some(text) = approval_question(args) else {
        return false;
    };
    let decision = about_retry(&text) || text.contains("pending approval") || text.contains("待审批");
    pending.iter().any(|a| {
        a.kind != hatch_tools::builtin::ask_user::ASK_KIND && (decision || text.contains(&a.id))
    })
}

#[cfg(test)]
#[path = "../tests/unit/unanswered.rs"]
mod tests;
