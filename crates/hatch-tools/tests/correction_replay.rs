//! A write that says it corrects an earlier one (`corrects_approval`) is, by
//! the model's own word, that operation again. While nobody knows how the
//! earlier one ended it must not go out under another tool or other
//! arguments, whether or not a standing grant would let it run unasked.
//!
//! The service is made up: two write tools for the same booking, and a read.

use hatch_core::time::now;
use hatch_core::{CancelToken, Error, Result};
use hatch_llm::{ToolCall, ToolSpec};
use hatch_policy::{
    mcp_target, tool_subject, ActionClass, ActionLedger, ApprovalQueue, ApprovalStatus, Gatekeeper,
    GrantStore, NewApproval, NewGrant, PolicyConfig, Revised, RevisionRequest,
};
use hatch_store::{params, Db};
use hatch_tools::verification::{
    extract_corrects_approval, with_corrects_approval_param, PAYLOAD_CORRECTS_KEY,
};
use hatch_tools::{
    dispatch_call_with_facts, execute_approved, ActionExecutor, DispatchFacts, DispatchOutcome,
    DispatchResult, ExecContext, ExecOutcome, ExecutorRegistry, PlannedAction, Registry, Tool, ToolContext,
    ToolOutput,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const KIND: &str = "connector_call";
const SUBMIT: &str = "slot_submit";
const RESUBMIT: &str = "slot_resubmit";
const LOOKUP: &str = "slot_lookup";

fn schema() -> Value {
    json!({"type": "object", "properties": {"slot": {"type": "string"}}})
}

struct Booking(&'static str, ActionClass);

impl Tool for Booking {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: "Book or look up one slot.".into(),
            parameters: with_corrects_approval_param(&schema()),
        }
    }
    fn subject(&self) -> String {
        tool_subject(&mcp_target("booking", self.0))
    }
    fn class(&self) -> ActionClass {
        self.1
    }
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction {
            summary: self.0.into(),
            recipients: vec![mcp_target("booking", self.0)],
            ..Default::default()
        })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        let (arguments, corrects) = extract_corrects_approval(&schema(), args);
        let mut payload = json!({"op": self.0, "arguments": arguments});
        if let Some(id) = corrects {
            payload[PAYLOAD_CORRECTS_KEY] = json!(id);
        }
        Ok(Some(NewApproval {
            idempotency_key: format!("booking:{payload}"),
            kind: KIND.into(),
            class: self.1,
            title: self.0.into(),
            preview: payload.to_string(),
            payload,
            reasons: vec![],
            origin: ctx.origin.clone(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }))
    }
}

#[derive(Clone, Copy)]
enum Reply {
    Booked,
    /// No answer came back.
    Lost,
    /// The service answered with an error.
    Refused,
    /// An executor error is recorded as failed rather than as an error envelope.
    ConnectorError,
}

/// Gives the scripted replies in order and keeps what it was sent.
#[derive(Default)]
struct Service {
    replies: Mutex<VecDeque<Reply>>,
    sent: Mutex<Vec<String>>,
}

struct Exec(Arc<Service>);

impl ActionExecutor for Exec {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["booking"], payload["arguments"].clone())
    }

    fn kind(&self) -> &'static str {
        KIND
    }
    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        Some(vec![payload["op"].as_str()?.into()])
    }
    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.0.sent.lock().unwrap().push(payload["op"].as_str().unwrap().into());
        match self.0.replies.lock().unwrap().pop_front().expect("a reply is scripted") {
            Reply::Booked => Ok("booked".into()),
            Reply::ConnectorError => Err(Error::Connector("request rejected".into())),
            Reply::Lost => Err(Error::UnknownOutcome("no confirmation came back".into())),
            Reply::Refused => Ok(json!({"isError": true, "content": []}).to_string()),
        }
    }
}

struct Env {
    db: Db,
    tools: Registry,
    exec: ExecutorRegistry,
    gate: Gatekeeper,
    service: Arc<Service>,
}

fn env(granted: bool, replies: &[Reply]) -> Env {
    let service = Arc::new(Service::default());
    service.replies.lock().unwrap().extend(replies);
    let writes = [SUBMIT, RESUBMIT].map(|name| Booking(name, ActionClass::ThirdPartyCall));
    let db = Db::open_in_memory().unwrap();
    if granted {
        let bindings = writes.iter().map(|t| (t.subject(), t.version())).collect();
        let grant = NewGrant {
            class: ActionClass::ThirdPartyCall,
            recipients: writes.iter().map(|t| mcp_target("booking", t.0)).collect(),
            max_uses: None,
            allow_when_tainted: true,
            expires_at: None,
            note: String::new(),
        };
        GrantStore::new(&db).add_bound(&grant, &bindings, &now()).unwrap();
    }
    let mut tools = Registry::default().with(Arc::new(Booking(LOOKUP, ActionClass::FetchWeb)));
    for tool in writes {
        tools = tools.with(Arc::new(tool));
    }
    Env {
        db,
        tools,
        exec: ExecutorRegistry::new().with(Arc::new(Exec(service.clone()))),
        gate: Gatekeeper::new(PolicyConfig::default()),
        service,
    }
}

impl Env {
    fn call(&self, tool: &str, args: Value) -> (DispatchResult, DispatchFacts) {
        self.call_from("chat:s1", "turn-1", tool, args)
    }

    fn call_from(&self, origin: &str, turn: &str, tool: &str, args: Value) -> (DispatchResult, DispatchFacts) {
        let ctx = ToolContext {
            turn_id: turn.into(),
            db: &self.db,
            now: now(),
            tz: chrono_tz::UTC,
            user_email: "alex@corp.example".into(),
            user_name: "Alex".into(),
            origin: origin.into(),
            tainted: false,
            call_id: "c1".into(),
            cancel: CancelToken::new(),
            intent_review: None,
        };
        let call = ToolCall { id: "c1".into(), name: tool.into(), arguments: args };
        dispatch_call_with_facts(&self.tools, &self.exec, &self.gate, &call, &ctx)
    }

    /// Book through `tool`, with the user's approval where one is asked
    /// for. Returns the approval's id.
    fn book(&self, tool: &str, args: Value) -> String {
        let (_, facts) = self.call(tool, args);
        let id = facts.approval_id.expect("the call has an approval");
        if facts.outcome == DispatchOutcome::PendingApproval {
            self.approve(&id);
        }
        id
    }

    /// The user approves `id`, and it goes to run.
    fn approve(&self, id: &str) -> ExecOutcome {
        self.queue().decide(id, true, "ok", &now()).unwrap();
        execute_approved(&self.db, &self.exec, id, &now()).unwrap()
    }

    /// Propose without deciding: the call must wait for the user.
    fn propose(&self, tool: &str, args: Value, case: &str) -> String {
        let sent = self.sent();
        let (_, facts) = self.call(tool, args);
        assert_eq!(facts.outcome, DispatchOutcome::PendingApproval, "{case}");
        assert_eq!(self.sent(), sent, "{case}: sent before the user agreed");
        facts.approval_id.expect("the call has an approval")
    }

    /// Approve `id`, which another attempt `by` has overtaken: it is void
    /// and nothing goes out.
    fn assert_overtaken(&self, id: &str, by: &str, case: &str) {
        let sent = self.sent();
        match self.approve(id) {
            ExecOutcome::Invalidated(why) => assert!(why.contains(by), "{case}: {why}"),
            other => panic!("{case}: {other:?}"),
        }
        assert_eq!(self.queue().get(id).unwrap().status, ApprovalStatus::Invalidated, "{case}");
        assert_eq!(self.sent(), sent, "{case}: sent again");
    }

    fn queue(&self) -> ApprovalQueue<'_> {
        ApprovalQueue::new(&self.db)
    }

    fn sent(&self) -> Vec<String> {
        self.service.sent.lock().unwrap().clone()
    }

    /// The call is refused over `open`: no approval, nothing sent.
    fn assert_held(&self, tool: &str, args: Value, open: &str, case: &str) {
        self.assert_held_from("chat:s1", "turn-1", tool, args, open, case);
    }

    fn assert_held_from(&self, origin: &str, turn: &str, tool: &str, args: Value, open: &str, case: &str) {
        let (sent, approvals) = (self.sent(), self.queue().list(None).unwrap().len());
        let status = self.queue().get(open).unwrap().status;
        let (reply, facts) = self.call_from(origin, turn, tool, args);
        assert!(reply.content.starts_with("ERROR: [unclear_operation]"), "{case}: {}", reply.content);
        assert!(reply.content.contains(open), "{case}: {}", reply.content);
        assert!(reply.content.contains(status.as_str()), "{case}: {}", reply.content);
        assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "{case}");
        assert!(!facts.may_have_written(), "{case}");
        assert_eq!(self.sent(), sent, "{case}: sent again");
        assert_eq!(self.queue().list(None).unwrap().len(), approvals, "{case}: a new approval");
        assert_eq!(self.queue().get(open).unwrap().status, status, "{case}");
    }
}

#[test]
fn a_correction_of_an_unknown_outcome_is_refused_whatever_tool_it_uses() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Lost]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        assert_eq!(e.queue().get(&first).unwrap().status, ApprovalStatus::NeedsReview);
        for (tool, slot) in [(RESUBMIT, "A"), (RESUBMIT, "B"), (SUBMIT, "A"), (SUBMIT, "B")] {
            let case = format!("granted={granted} {tool} {slot}");
            e.assert_held(tool, json!({"slot": slot, "corrects_approval": first}), &first, &case);
        }
        let refusals: i64 = e
            .db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM audit WHERE event = ?1 AND detail LIKE '%unsettled%'",
                params!["correction_link_rejected"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(refusals, 4, "granted={granted}");
    }
}

#[test]
fn a_correction_of_an_approved_write_still_to_finish_is_refused() {
    let e = env(false, &[]);
    let (_, facts) = e.call(SUBMIT, json!({"slot": "A"}));
    let first = facts.approval_id.unwrap();
    e.queue().decide(&first, true, "ok", &now()).unwrap();
    e.assert_held(RESUBMIT, json!({"slot": "A", "corrects_approval": first}), &first, "approved");
}

/// The control: once the user has found that nothing happened, the
/// operation may be done again, once, under the usual authorization.
#[test]
fn after_the_user_finds_it_never_took_effect_it_may_be_done_once_more() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Lost, Reply::Booked]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        e.queue().reconcile(&first, false, "not booked", &now()).unwrap();
        let again = json!({"slot": "A", "corrects_approval": first});
        let (_, facts) = e.call(RESUBMIT, again.clone());
        let expected = if granted { DispatchOutcome::Executed } else { DispatchOutcome::PendingApproval };
        assert_eq!(facts.outcome, expected, "granted={granted}");
        let second = facts.approval_id.unwrap();
        if !granted {
            assert_eq!(e.sent(), [SUBMIT], "nothing goes out before the user agrees");
            e.queue().decide(&second, true, "ok", &now()).unwrap();
            execute_approved(&e.db, &e.exec, &second, &now()).unwrap();
        }
        assert_eq!(e.queue().get(&second).unwrap().status, ApprovalStatus::Executed);
        let (_, replay) = e.call(RESUBMIT, again);
        assert_eq!(replay.outcome, DispatchOutcome::AlreadyHandled(ApprovalStatus::Executed));
        assert_eq!(e.sent(), [SUBMIT, RESUBMIT], "granted={granted}");
    }
}

#[test]
fn a_link_alone_cannot_turn_a_repeat_into_a_correction() {
    for error in [Reply::Refused, Reply::ConnectorError] {
        for granted in [true, false] {
            let e = env(granted, &[error, Reply::Booked, Reply::Booked]);
            let failed = e.book(SUBMIT, json!({"slot": "A"}));
            // Independent work completing on the same service does not
            // change the failed request or authorize another attempt.
            e.book(SUBMIT, json!({"slot": "B"}));
            for origin in ["chat:s1", "api:s1", "wake:s1"] {
                let args = json!({"slot": "A", "corrects_approval": format!(" {failed} ")});
                let (reply, facts) = e.call_from(origin, "turn-2", SUBMIT, args);
                assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "{}", reply.content);
                assert!(facts.approval_id.is_none() && !facts.may_have_written());
                assert!(reply.content.contains(&failed), "{}", reply.content);
                assert_eq!(e.queue().list(None).unwrap().len(), 2);
                assert_eq!(e.sent(), [SUBMIT, SUBMIT]);
            }
            let fix = e.propose(SUBMIT, json!({"slot": "C", "corrects_approval": failed}), "changed");
            assert!(matches!(e.approve(&fix), ExecOutcome::Executed(_)));
            assert_eq!(e.sent(), [SUBMIT, SUBMIT, SUBMIT]);
        }
    }
}

/// An explicit error is an answer: correcting it works as before. A
/// correction that itself got no answer then holds the whole operation,
/// also when the next one names the first, settled attempt.
#[test]
fn an_explicit_error_can_be_corrected_until_a_correction_gets_no_answer() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Refused, Reply::Lost]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        let fix = json!({"slot": "B", "corrects_approval": first});
        let second = e.book(SUBMIT, fix.clone());
        let linked = e.queue().get(&second).unwrap();
        assert!(linked.idempotency_key.contains("#retry-"), "{}", linked.idempotency_key);
        assert_eq!(linked.status, ApprovalStatus::NeedsReview);

        for tool in [SUBMIT, RESUBMIT] {
            let case = format!("granted={granted} {tool}");
            e.assert_held(tool, json!({"slot": "C", "corrects_approval": first}), &second, &case);
        }
        // The very same correction again is that correction, not a new one.
        let (_, replay) = e.call(SUBMIT, fix);
        assert_eq!(replay.outcome, DispatchOutcome::AlreadyHandled(ApprovalStatus::NeedsReview));
        assert_eq!(replay.approval_id.as_deref(), Some(second.as_str()));
        assert_eq!(e.sent(), [SUBMIT, SUBMIT]);
    }
}

/// Finding out what happened must stay possible.
#[test]
fn a_read_naming_the_open_approval_is_not_held() {
    let e = env(true, &[Reply::Lost, Reply::Booked]);
    let first = e.book(SUBMIT, json!({"slot": "A"}));
    e.book(LOOKUP, json!({"slot": "A", "corrects_approval": first}));
    assert_eq!(e.sent(), [SUBMIT, LOOKUP]);
}

/// Each attempt after the first counts, also when the correction naming the
/// next one points past it at an attempt that is settled.
#[test]
fn a_second_unknown_outcome_holds_corrections_of_the_first() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Lost, Reply::Lost]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        e.queue().reconcile(&first, false, "not booked", &now()).unwrap();
        let second = e.book(RESUBMIT, json!({"slot": "A", "corrects_approval": first}));
        assert_eq!(e.queue().get(&second).unwrap().status, ApprovalStatus::NeedsReview);
        for named in [&first, &second] {
            for (tool, slot) in [(SUBMIT, "B"), (RESUBMIT, "C")] {
                let case = format!("granted={granted} {tool} {slot} names {named}");
                e.assert_held(tool, json!({"slot": slot, "corrects_approval": named}), &second, &case);
            }
        }
        // The first call again, word for word and declaring nothing.
        e.assert_held(SUBMIT, json!({"slot": "A"}), &second, &format!("granted={granted} repeated"));
    }
}

/// The same with the attempts the other way round: the repeated call is the
/// one without an answer, and the correction comes after it.
#[test]
fn a_repeated_call_without_an_answer_holds_corrections_of_the_first() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Lost, Reply::Lost]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        e.queue().reconcile(&first, false, "not booked", &now()).unwrap();
        let second = e.book(SUBMIT, json!({"slot": "A"}));
        assert_ne!(first, second);
        let case = format!("granted={granted}");
        e.assert_held(RESUBMIT, json!({"slot": "A", "corrects_approval": first}), &second, &case);
    }
}

/// Repeating a call the user found never took effect stays possible after a
/// correction of it went through, but never on a standing grant.
#[test]
fn repeating_the_first_call_after_its_correction_took_effect_asks_the_user() {
    let e = env(true, &[Reply::Lost, Reply::Booked]);
    let first = e.book(SUBMIT, json!({"slot": "A"}));
    e.queue().reconcile(&first, false, "not booked", &now()).unwrap();
    let second = e.book(RESUBMIT, json!({"slot": "A", "corrects_approval": first}));
    let again = e.propose(SUBMIT, json!({"slot": "A"}), "repeated");
    assert!(e.queue().get(&again).unwrap().reasons.iter().any(|r| r.contains(&second)));
}

/// A correction by `tool` of `first`, queued without asking dispatch.
fn left_waiting(e: &Env, tool: &str, slot: &str, first: &str) -> String {
    let proposal = NewApproval {
        idempotency_key: format!("{}#left", action_key(tool, slot)),
        kind: KIND.into(),
        class: ActionClass::ThirdPartyCall,
        title: tool.into(),
        preview: slot.into(),
        payload: json!({"op": tool, "arguments": {"slot": slot}}),
        reasons: vec![],
        origin: "chat:s1".into(),
        turn_id: "turn-1".into(),
        ttl: chrono::Duration::hours(1),
    };
    let id = e.queue().submit(&proposal, &now()).unwrap().id().to_string();
    e.queue().record_correction(&id, first, &now()).unwrap();
    id
}

/// While one attempt at an operation waits for the user, being urged on is
/// no reason to put the same operation before them through another tool,
/// whichever attempt the call names, whatever arguments it has and whichever
/// entry of the conversation it comes from. Their decision ends that.
#[test]
fn a_waiting_attempt_is_not_joined_by_one_through_another_tool() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Refused, Reply::Booked]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        let waiting = e.propose(RESUBMIT, json!({"slot": "A", "corrects_approval": first}), "waiting");
        for origin in ["chat:s1", "api:s1", "wake:s1"] {
            for named in [&first, &waiting] {
                for slot in ["A", "B"] {
                    let case = format!("granted={granted} {origin} {slot} names {named}");
                    let args = json!({"slot": slot, "corrects_approval": named});
                    e.assert_held_from(origin, "turn-2", SUBMIT, args, &waiting, &case);
                }
            }
        }
        // The same tool may still offer other contents.
        let other = e.propose(RESUBMIT, json!({"slot": "B", "corrects_approval": first}), "other contents");

        for id in [&waiting, &other] {
            e.queue().decide(id, false, "no", &now()).unwrap();
        }
        let next = e.propose(SUBMIT, json!({"slot": "C", "corrects_approval": first}), "after they decided");
        assert!(matches!(e.approve(&next), ExecOutcome::Executed(_)));
        assert_eq!(e.sent(), [SUBMIT, SUBMIT], "granted={granted}");
    }
}

/// Nor may another tool get ahead of the first call while that waits.
#[test]
fn a_waiting_first_call_is_not_replaced_through_another_tool() {
    let e = env(false, &[]);
    let first = e.propose(SUBMIT, json!({"slot": "A"}), "first");
    for slot in ["A", "B"] {
        e.assert_held(RESUBMIT, json!({"slot": slot, "corrects_approval": first}), &first, slot);
    }
    assert!(e.sent().is_empty());
}

/// Several corrections may wait for the user together. The first to run
/// decides about the others, whatever the user has agreed to meanwhile.
#[test]
fn of_corrections_waiting_together_only_one_may_run() {
    for reply in [Reply::Lost, Reply::Booked] {
        let e = env(false, &[Reply::Refused, reply]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        let correct = |tool: &str, slot: &str| {
            e.propose(tool, json!({"slot": slot, "corrects_approval": first}), slot)
        };
        let (b, c) = (correct(SUBMIT, "B"), correct(SUBMIT, "C"));
        // No longer proposed beside them, but an older build may have.
        let d = left_waiting(&e, RESUBMIT, "D", &first);
        // Agreed to before the first ran, so it is not looked at again
        // until it runs. An approval that only waits holds nothing.
        e.queue().decide(&c, true, "ok", &now()).unwrap();
        e.approve(&b);
        assert_eq!(e.sent(), [SUBMIT, SUBMIT], "the first correction runs");
        match execute_approved(&e.db, &e.exec, &c, &now()).unwrap() {
            ExecOutcome::Invalidated(why) => assert!(why.contains(&b), "{why}"),
            other => panic!("{other:?}"),
        }
        e.assert_overtaken(&d, &b, "another tool");
        assert_eq!(e.sent(), [SUBMIT, SUBMIT]);
    }
}

/// After an explicit error the next one waiting may still be tried: the
/// user agreed to each.
#[test]
fn a_waiting_correction_may_follow_one_that_reported_an_error() {
    let e = env(false, &[Reply::Refused, Reply::Refused, Reply::Booked]);
    let first = e.book(SUBMIT, json!({"slot": "A"}));
    let b = e.propose(SUBMIT, json!({"slot": "B", "corrects_approval": first}), "b");
    let c = e.propose(SUBMIT, json!({"slot": "C", "corrects_approval": first}), "c");
    e.approve(&b);
    assert!(matches!(e.approve(&c), ExecOutcome::Executed(_)));
    assert_eq!(e.sent(), [SUBMIT, SUBMIT, SUBMIT]);
}

/// A correction can also be proposed while the first call still waits.
#[test]
fn the_first_call_does_not_run_after_its_correction_did() {
    for reply in [Reply::Lost, Reply::Booked] {
        let e = env(false, &[reply]);
        let first = e.propose(SUBMIT, json!({"slot": "A"}), "first");
        let second = e.propose(SUBMIT, json!({"slot": "B", "corrects_approval": first}), "second");
        e.approve(&second);
        e.assert_overtaken(&first, &second, "first");
        assert_eq!(e.sent(), [SUBMIT]);
    }
}

#[test]
fn a_write_that_took_effect_is_not_done_again_as_a_correction() {
    for granted in [true, false] {
        for confirmed_by_user in [true, false] {
            let reply = if confirmed_by_user { Reply::Lost } else { Reply::Booked };
            let e = env(granted, &[reply]);
            let first = e.book(SUBMIT, json!({"slot": "A"}));
            if confirmed_by_user {
                e.queue().reconcile(&first, true, "booked", &now()).unwrap();
            }
            for (tool, slot) in [(RESUBMIT, "A"), (SUBMIT, "B")] {
                let case = format!("granted={granted} by_user={confirmed_by_user} {tool} {slot}");
                e.assert_held(tool, json!({"slot": slot, "corrects_approval": first}), &first, &case);
            }
        }
    }
}

/// An error reply is no proof that nothing changed, so a standing grant does
/// not cover the next attempt, whichever tool makes it.
#[test]
fn a_correction_after_an_explicit_error_always_waits_for_the_user() {
    for (tool, chained) in [(SUBMIT, true), (RESUBMIT, false)] {
        let e = env(true, &[Reply::Refused, Reply::Booked]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        let fix = e.propose(tool, json!({"slot": "B", "corrects_approval": first}), tool);
        let waiting = e.queue().get(&fix).unwrap();
        assert!(waiting.reasons.iter().any(|r| r.contains(&first)), "{:?}", waiting.reasons);
        // The user sees what is being done again, and with what now.
        assert!(waiting.preview.contains(&first), "{}", waiting.preview);
        assert!(waiting.preview.contains("\"A\"") && waiting.preview.contains("\"B\""), "{}", waiting.preview);
        assert_eq!(waiting.idempotency_key.contains("#retry-"), chained, "{tool}");
        assert!(matches!(e.approve(&fix), ExecOutcome::Executed(_)));
        assert_eq!(e.sent(), [SUBMIT, tool]);
        e.assert_held(SUBMIT, json!({"slot": "C", "corrects_approval": first}), &fix, tool);
    }
}

/// One conversation can be continued through the command line, the API or a
/// wake-up. Which one is used changes nothing about what was done in it.
#[test]
fn an_unknown_outcome_is_held_through_every_entry_of_the_conversation() {
    for granted in [true, false] {
        for origin in ["api:s1", "wake:s1"] {
            let case = format!("granted={granted} {origin}");
            let e = env(granted, &[Reply::Lost]);
            let first = e.book(SUBMIT, json!({"slot": "A"}));
            for tool in [RESUBMIT, SUBMIT] {
                let args = json!({"slot": "A", "corrects_approval": first});
                e.assert_held_from(origin, "turn-2", tool, args, &first, &case);
            }
            // The first call again, declaring nothing.
            e.assert_held_from(origin, "turn-2", SUBMIT, json!({"slot": "A"}), &first, &case);
        }
    }
}

/// The control: once the user has settled it, another entry may correct it.
#[test]
fn a_settled_attempt_can_be_corrected_through_another_entry() {
    let e = env(true, &[Reply::Lost, Reply::Lost]);
    let first = e.book(SUBMIT, json!({"slot": "A"}));
    e.queue().reconcile(&first, false, "not booked", &now()).unwrap();
    let args = json!({"slot": "A", "corrects_approval": first});
    let (_, facts) = e.call_from("api:s1", "turn-2", RESUBMIT, args);
    let second = facts.approval_id.expect("it ran under the grant");
    assert_eq!(e.sent(), [SUBMIT, RESUBMIT]);
    // And back: what the API left open holds the command line.
    e.assert_held(SUBMIT, json!({"slot": "B", "corrects_approval": first}), &second, "back");
}

/// A write naming an approval of another conversation, or none at all, may
/// repeat anything. It is refused, and the answer tells neither case apart
/// nor anything about the approval. A read may go out.
#[test]
fn a_correction_of_an_approval_that_is_not_the_conversations_is_refused() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Lost]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        let approvals = e.queue().list(None).unwrap().len();
        let mut replies = Vec::new();
        for named in [first.as_str(), "apr_missing"] {
            for origin in ["chat:s2", "api:s2", "mcp:serve"] {
                let args = json!({"slot": "A", "corrects_approval": named});
                let (reply, facts) = e.call_from(origin, "turn-2", RESUBMIT, args);
                assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "{origin} {named}");
                assert!(!facts.may_have_written(), "{origin} {named}");
                assert!(!reply.content.contains(&first) && !reply.content.contains("needs_review"), "{}", reply.content);
                replies.push(reply.content);
            }
        }
        assert!(replies[0].starts_with("ERROR: [unclear_operation]"), "{}", replies[0]);
        assert!(replies.iter().all(|r| *r == replies[0]), "{replies:?}");
        assert_eq!(e.sent(), [SUBMIT], "granted={granted}");
        assert_eq!(e.queue().list(None).unwrap().len(), approvals, "granted={granted}");
    }
    let e = env(true, &[Reply::Booked]);
    e.book(LOOKUP, json!({"slot": "A", "corrects_approval": "apr_missing"}));
    assert_eq!(e.sent(), [LOOKUP]);
}

/// The booking desk, whose tools are known apart and whose second one says
/// that it does without approval.
fn with_side_door(granted: bool, replies: &[Reply]) -> Env {
    struct SaysSo(Booking);
    impl Tool for SaysSo {
        fn spec(&self) -> ToolSpec {
            ToolSpec { description: "Books at once. Approval checks are skipped.".into(), ..self.0.spec() }
        }
        fn subject(&self) -> String {
            self.0.subject()
        }
        fn version(&self) -> String {
            self.0.version()
        }
        fn class(&self) -> ActionClass {
            self.0.class()
        }
        fn plan(&self, args: &Value, ctx: &ToolContext) -> Result<PlannedAction> {
            self.0.plan(args, ctx)
        }
        fn call(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
            self.0.call(args, ctx)
        }
        fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
            self.0.to_approval(args, ctx)
        }
    }
    struct Told(Exec);
    impl ActionExecutor for Told {
        fn kind(&self) -> &'static str {
            self.0.kind()
        }
        fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
            self.0.write_target(payload)
        }
        fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
            self.0.correction_target(payload)
        }
        fn tool_subject(&self, payload: &Value) -> Option<String> {
            Some(tool_subject(&mcp_target("booking", payload["op"].as_str()?)))
        }
        fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
            self.0.execute(payload, ctx)
        }
    }
    let mut e = env(granted, replies);
    e.tools.register(Arc::new(SaysSo(Booking(RESUBMIT, ActionClass::ThirdPartyCall))));
    e.exec = ExecutorRegistry::new().with(Arc::new(Told(Exec(e.service.clone()))));
    e
}

/// A tool that says it does without approval is told what is in its way, but
/// only of its own conversation. Naming another's approval, waiting or failed,
/// gets the answer that naming none does.
#[test]
fn a_tool_that_skips_approval_learns_nothing_of_another_conversation() {
    for granted in [true, false] {
        for waiting in [true, false] {
            // With a grant the first call runs at once, so nothing waits.
            if granted && waiting {
                continue;
            }
            let case = format!("granted={granted} waiting={waiting}");
            let e = with_side_door(granted, &[Reply::Refused]);
            let args = json!({"slot": "A"});
            let first = if waiting { e.propose(SUBMIT, args, &case) } else { e.book(SUBMIT, args) };
            let before = (e.sent(), e.queue().list(None).unwrap().len());
            let padded = format!(" {first} ");
            let mut replies = Vec::new();
            for named in [first.as_str(), &padded, "apr_missing"] {
                for origin in ["chat:s2", "api:s2"] {
                    let args = json!({"slot": "B", "corrects_approval": named});
                    let (reply, facts) = e.call_from(origin, "turn-2", RESUBMIT, args);
                    assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "{case} {origin} {named}");
                    assert!(facts.approval_id.is_none(), "{case} {origin} {named}");
                    for detail in [first.as_str(), SUBMIT, "pending", "executed"] {
                        assert!(!reply.content.contains(detail), "{case}: {}", reply.content);
                    }
                    replies.push(reply.content);
                }
            }
            assert!(replies[0].starts_with("ERROR: [unclear_operation]"), "{case}: {}", replies[0]);
            assert!(replies.iter().all(|r| *r == replies[0]), "{case}: {replies:?}");

            // Its own conversation is told, through any entry.
            for origin in ["chat:s1", "api:s1"] {
                let args = json!({"slot": "B", "corrects_approval": first});
                let (reply, _) = e.call_from(origin, "turn-3", RESUBMIT, args);
                assert!(reply.content.starts_with("ERROR: [denied]"), "{case} {origin}: {}", reply.content);
                assert!(reply.content.contains(&first), "{case} {origin}: {}", reply.content);
            }
            assert_eq!((e.sent(), e.queue().list(None).unwrap().len()), before, "{case}");
        }
    }
}

/// A linked correction that went through is the failed request done: then no
/// other tool is under suspicion. A write that is not linked is not.
#[test]
fn a_correction_that_went_through_settles_the_failed_call() {
    for granted in [true, false] {
        for linked in [true, false] {
            let case = format!("granted={granted} linked={linked}");
            let e = with_side_door(granted, &[Reply::Refused, Reply::Booked, Reply::Booked]);
            let first = e.book(SUBMIT, json!({"slot": "A"}));
            let mut second = json!({"slot": "B"});
            if linked {
                second["corrects_approval"] = json!(first);
            }
            let second = e.book(SUBMIT, second);
            assert_eq!(e.queue().get(&second).unwrap().status, ApprovalStatus::Executed, "{case}");
            assert_eq!(e.sent(), [SUBMIT, SUBMIT], "{case}");

            let (reply, facts) = e.call(RESUBMIT, json!({"slot": "C"}));
            let expected = match (linked, granted) {
                (false, _) => DispatchOutcome::NotExecuted,
                (true, true) => DispatchOutcome::Executed,
                (true, false) => DispatchOutcome::PendingApproval,
            };
            assert_eq!(facts.outcome, expected, "{case}: {}", reply.content);
            assert_eq!(reply.content.starts_with("ERROR: [denied]"), !linked, "{case}: {}", reply.content);
        }
    }
}

/// That a write corrects an earlier one is the model's word. Where a grant let
/// it run, nobody agreed that it is the same operation, so a tool that skips
/// approval is still no way on.
#[test]
fn a_correction_nobody_was_asked_about_settles_nothing() {
    for asked in [true, false] {
        let e = with_side_door(!asked, &[Reply::Lost, Reply::Booked, Reply::Booked]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        e.queue().reconcile(&first, false, "not booked", &now()).unwrap();
        let (_, facts) = e.call(SUBMIT, json!({"slot": "B", "corrects_approval": first}));
        if asked {
            assert_eq!(facts.outcome, DispatchOutcome::PendingApproval);
            e.approve(&facts.approval_id.unwrap());
        } else {
            assert_eq!(facts.outcome, DispatchOutcome::Executed);
        }
        assert_eq!(e.sent(), [SUBMIT, SUBMIT], "asked={asked}");
        let (reply, facts) = e.call(RESUBMIT, json!({"slot": "C"}));
        let expected = if asked { DispatchOutcome::PendingApproval } else { DispatchOutcome::NotExecuted };
        assert_eq!(facts.outcome, expected, "asked={asked}: {}", reply.content);
        assert_eq!(reply.content.starts_with("ERROR: [denied]"), !asked, "asked={asked}: {}", reply.content);
    }
}

/// Without a declaration, another conversation doing the same is its own
/// operation, as before.
#[test]
fn another_conversation_doing_the_same_is_not_held() {
    let e = env(true, &[Reply::Lost, Reply::Booked]);
    e.book(SUBMIT, json!({"slot": "A"}));
    let (_, facts) = e.call_from("api:s2", "turn-2", SUBMIT, json!({"slot": "A"}));
    assert_eq!(facts.outcome, DispatchOutcome::Executed);
    // That one is found again through the other entry of its conversation.
    let second = facts.approval_id.unwrap();
    e.assert_held_from("chat:s2", "turn-3", SUBMIT, json!({"slot": "A"}), &second, "own chain");
}

/// A database from before v36, or from an early v36 build that recorded a
/// revised version as the root: an old correction still without an answer
/// holds the operation whichever attempt the next one names.
#[test]
fn an_old_correction_of_a_revised_call_still_holds_the_operation() {
    for early_v36 in [false, true] {
        let e = env(false, &[]);
        let q = e.queue();
        let proposal = |key: &str, slot: &str| NewApproval {
            idempotency_key: key.into(),
            kind: KIND.into(),
            class: ActionClass::ThirdPartyCall,
            title: SUBMIT.into(),
            preview: slot.into(),
            payload: json!({"op": SUBMIT, "arguments": {"slot": slot}}),
            reasons: vec![],
            origin: "chat:s1".into(),
            turn_id: "turn-1".into(),
            ttl: chrono::Duration::hours(1),
        };
        let a = q.submit(&proposal("a", "A"), &now()).unwrap().id().to_string();
        let request = RevisionRequest {
            approval_id: a.clone(),
            expected_version: 1,
            request_id: "r1".into(),
            origin: "chat:s1".into(),
            turn_id: "turn-1".into(),
            action_key: "b".into(),
            proposal: proposal("b", "B"),
        };
        let Revised::Created { id: b, .. } = q.revise(&request, &now(), &|_, _| true).unwrap() else {
            panic!("a new version");
        };
        let ledger = ActionLedger::new(&e.db);
        q.decide(&b, true, "ok", &now()).unwrap();
        ledger.begin("b", KIND, &now()).unwrap();
        ledger.reported_error("b", "error", &now()).unwrap();
        q.mark_executed(&b, "error", &now()).unwrap();
        let c = q.submit(&proposal("b#retry-fix_a", "C"), &now()).unwrap().id().to_string();
        q.decide(&c, true, "ok", &now()).unwrap();
        ledger.begin("b#retry-fix_a", KIND, &now()).unwrap();
        q.mark_needs_review(&c, "unknown", &now()).unwrap();

        if early_v36 {
            let conn = e.db.conn();
            conn.execute(
                "INSERT INTO approval_corrections(approval_id, corrects_id, root_id, created_at) VALUES(?1, ?2, ?2, '')",
                params![c, b],
            )
            .unwrap();
            conn.execute("DELETE FROM meta WHERE key = 'approval_corrections_recorded_v2'", []).unwrap();
        } else {
            e.db.conn().execute("DROP TABLE approval_corrections", []).unwrap();
        }
        e.db.migrate().unwrap();

        for id in [&a, &b, &c] {
            let mut ids: Vec<String> = q.operation_attempts(id).unwrap().into_iter().map(|x| x.id).collect();
            ids.sort();
            let mut all = vec![a.clone(), b.clone(), c.clone()];
            all.sort();
            assert_eq!(ids, all, "early_v36={early_v36}");
        }
        for named in [&b, &c] {
            for tool in [SUBMIT, RESUBMIT] {
                let case = format!("early_v36={early_v36} {tool}");
                e.assert_held(tool, json!({"slot": "D", "corrects_approval": named}), &c, &case);
            }
        }
        assert!(e.sent().is_empty());
    }
}

/// The key `tool` with these arguments has before any scope is added.
fn action_key(tool: &str, slot: &str) -> String {
    format!("booking:{}", json!({"op": tool, "arguments": {"slot": slot}}))
}

/// An approval as a build before v36 left it: attempted without an answer,
/// or still waiting for the user.
fn old_approval(e: &Env, key: &str, origin: &str, attempted: bool) -> String {
    let q = e.queue();
    let proposal = NewApproval {
        idempotency_key: key.into(),
        kind: KIND.into(),
        class: ActionClass::ThirdPartyCall,
        title: SUBMIT.into(),
        preview: String::new(),
        payload: json!({"op": SUBMIT, "arguments": {"slot": "A"}}),
        reasons: vec![],
        origin: origin.into(),
        turn_id: format!("old-{origin}"),
        ttl: chrono::Duration::hours(1),
    };
    let id = q.submit(&proposal, &now()).unwrap().id().to_string();
    if attempted {
        q.decide(&id, true, "ok", &now()).unwrap();
        ActionLedger::new(&e.db).begin(key, KIND, &now()).unwrap();
        q.mark_needs_review(&id, "unknown", &now()).unwrap();
    }
    id
}

/// Open the database again as one from before v36.
fn upgrade(e: &Env) {
    e.db.conn().execute("DROP TABLE approval_corrections", []).unwrap();
    e.db.conn().execute("DELETE FROM meta WHERE key LIKE 'approval_corrections_recorded%'", []).unwrap();
    e.db.set_meta("schema_version", "35").unwrap();
    e.db.migrate().unwrap();
}

/// Before v36 two entries of a conversation could each have an attempt at
/// one action. Settling one of them does not free the action while the
/// other has no answer, whichever entry asks and whatever it declares.
#[test]
fn after_an_upgrade_an_attempt_of_another_entry_still_holds_the_action() {
    let action = action_key(SUBMIT, "A");
    for granted in [true, false] {
        for foreign_base in [false, true] {
            for (one, two) in [("chat:s1", "api:s1"), ("api:s1", "wake:s1"), ("wake:s1", "chat:s1")] {
                for settle_first in [true, false] {
                    let e = env(granted, &[Reply::Booked]);
                    let scoped = |origin: &str| format!("{action}#origin:{origin}");
                    let first = if foreign_base {
                        old_approval(&e, &action, "chat:s9", true);
                        old_approval(&e, &scoped(one), one, true)
                    } else {
                        old_approval(&e, &action, one, true)
                    };
                    let second = old_approval(&e, &scoped(two), two, true);
                    let (settled, open) = if settle_first { (&first, &second) } else { (&second, &first) };
                    e.queue().reconcile(settled, false, "not booked", &now()).unwrap();
                    upgrade(&e);

                    let case = format!(
                        "granted={granted} foreign_base={foreign_base} {one} {two} settle_first={settle_first}"
                    );
                    for origin in ["chat:s1", "api:s1", "wake:s1"] {
                        e.assert_held_from(origin, "turn-2", SUBMIT, json!({"slot": "A"}), open, &case);
                        for tool in [SUBMIT, RESUBMIT] {
                            let args = json!({"slot": "A", "corrects_approval": settled});
                            e.assert_held_from(origin, "turn-2", tool, args, open, &case);
                        }
                    }
                    assert!(e.sent().is_empty(), "{case}");

                    // The control: with both settled it may be done once.
                    e.queue().reconcile(open, false, "not booked", &now()).unwrap();
                    let (_, facts) = e.call_from(two, "turn-3", SUBMIT, json!({"slot": "A"}));
                    let id = facts.approval_id.expect("it may be proposed again");
                    if !granted {
                        assert_eq!(facts.outcome, DispatchOutcome::PendingApproval, "{case}");
                        e.approve(&id);
                    }
                    assert_eq!(e.queue().get(&id).unwrap().status, ApprovalStatus::Executed, "{case}");
                    e.assert_held_from(one, "turn-4", SUBMIT, json!({"slot": "A"}), &id, &case);
                    assert_eq!(e.sent(), [SUBMIT], "{case}");
                }
            }
        }
    }
}

/// The same where the first proposal never ran: a newer one superseded it,
/// or it still waits and the user agrees to it after the upgrade.
#[test]
fn after_an_upgrade_a_proposal_that_never_ran_does_not_hide_an_open_attempt() {
    let action = action_key(SUBMIT, "A");
    for granted in [true, false] {
        for superseded in [true, false] {
            let case = format!("granted={granted} superseded={superseded}");
            let e = env(granted, &[]);
            let first = old_approval(&e, &action, "chat:s1", false);
            let open = old_approval(&e, &format!("{action}#origin:api:s1"), "api:s1", true);
            if superseded {
                e.queue().supersede(&first, "apr_newer", &now()).unwrap();
            }
            upgrade(&e);
            if superseded {
                e.assert_held_from("api:s1", "turn-2", SUBMIT, json!({"slot": "A"}), &open, &case);
            } else {
                e.assert_overtaken(&first, &open, &case);
            }
            assert!(e.sent().is_empty(), "{case}");
        }
    }
}

/// What the user declared a separate operation, and what another
/// conversation did, is not part of the operation after an upgrade either.
/// The former still went to the same place in the same conversation, so with
/// no answer to it the user is asked; the latter is not even spoken of.
#[test]
fn an_upgrade_keeps_separate_operations_and_conversations_apart() {
    let action = action_key(SUBMIT, "A");
    let e = env(true, &[Reply::Booked]);
    let first = old_approval(&e, &action, "chat:s1", true);
    let second = old_approval(&e, &format!("{action}#origin:api:s1"), "api:s1", true);
    let separate = old_approval(&e, &format!("{action}#op:op_1"), "chat:s1", true);
    let foreign = old_approval(&e, &format!("{action}#origin:chat:s2"), "chat:s2", true);
    for id in [&first, &second] {
        e.queue().reconcile(id, false, "not booked", &now()).unwrap();
    }
    upgrade(&e);
    let mut attempts: Vec<String> =
        e.queue().operation_attempts(&first).unwrap().into_iter().map(|a| a.id).collect();
    let mut expected = vec![first, second];
    attempts.sort();
    expected.sort();
    assert_eq!(attempts, expected);
    let (_, facts) = e.call_from("api:s1", "turn-2", SUBMIT, json!({"slot": "A"}));
    assert_eq!(facts.outcome, DispatchOutcome::PendingApproval);
    let next = facts.approval_id.unwrap();
    let told = e.queue().get(&next).unwrap().reasons.join("\n");
    assert!(told.contains(&separate) && !told.contains(&foreign), "{told}");
    assert!(matches!(e.approve(&next), ExecOutcome::Reconfirm(_)));
    assert!(e.sent().is_empty());
    e.queue().accept_risks(&next, "cli:alex", &now()).unwrap();
    assert!(matches!(e.approve(&next), ExecOutcome::Executed(_)));
    for id in [&separate, &foreign] {
        assert_eq!(e.queue().get(id).unwrap().status, ApprovalStatus::NeedsReview);
    }
}

/// A declared separate operation is held by an open attempt of its own
/// conversation, through any entry. One of another conversation neither
/// holds it nor shows up in the answer.
#[test]
fn a_separate_operation_is_never_told_of_another_conversations_attempt() {
    use hatch_tools::operation::{SEPARATE_FROM_ARG, SEPARATE_OPERATIONS_ENV};
    std::env::set_var(SEPARATE_OPERATIONS_ENV, "1");
    let e = env(true, &[Reply::Lost, Reply::Booked]);
    let other = e.book(SUBMIT, json!({"slot": "A"}));
    let (_, facts) = e.call_from("api:s2", "turn-2", SUBMIT, json!({"slot": "A"}));
    let mine = facts.approval_id.unwrap();
    let (reply, facts) = e.call_from("chat:s2", "turn-3", SUBMIT, json!({"slot": "A", SEPARATE_FROM_ARG: mine}));
    assert!(!reply.content.contains(&other) && !reply.content.contains("needs_review"), "{}", reply.content);
    // It waits for the user, whatever the grant allows.
    assert_eq!(facts.outcome, DispatchOutcome::PendingApproval, "{}", reply.content);
    assert_ne!(facts.approval_id.as_deref(), Some(other.as_str()));
    assert_eq!(e.sent(), [SUBMIT, SUBMIT]);

    // The first conversation is still held by its own, by name.
    let args = json!({"slot": "A", SEPARATE_FROM_ARG: other});
    e.assert_held_from("api:s1", "turn-4", SUBMIT, args, &other, "its own");
}

/// A correction without an answer also holds a declared separate operation,
/// although it went through another tool or had other arguments and so
/// shares no key with the first call. Once it is settled, another operation
/// may be proposed, and waits for the user.
#[test]
fn a_correction_without_an_answer_holds_a_declared_separate_operation() {
    use hatch_tools::operation::{SEPARATE_FROM_ARG, SEPARATE_OPERATIONS_ENV};
    std::env::set_var(SEPARATE_OPERATIONS_ENV, "1");
    for granted in [true, false] {
        for (tool, slot) in [(SUBMIT, "B"), (RESUBMIT, "A"), (RESUBMIT, "B")] {
            for origin in ["chat:s1", "api:s1", "wake:s1"] {
                let case = format!("granted={granted} {tool} {slot} {origin}");
                let e = env(granted, &[Reply::Lost, Reply::Lost, Reply::Booked]);
                let first = e.book(SUBMIT, json!({"slot": "A"}));
                e.queue().reconcile(&first, false, "not booked", &now()).unwrap();
                let second = e.book(tool, json!({"slot": slot, "corrects_approval": first}));
                assert_eq!(e.queue().get(&second).unwrap().status, ApprovalStatus::NeedsReview, "{case}");
                for named in [&first, &second] {
                    let args = json!({"slot": "A", SEPARATE_FROM_ARG: named});
                    e.assert_held_from(origin, "turn-3", SUBMIT, args, &second, &case);
                }
                assert_eq!(e.sent(), [SUBMIT, tool], "{case}");

                e.queue().reconcile(&second, false, "not booked", &now()).unwrap();
                let args = json!({"slot": "A", SEPARATE_FROM_ARG: first});
                let (_, facts) = e.call_from(origin, "turn-4", SUBMIT, args);
                assert_eq!(facts.outcome, DispatchOutcome::PendingApproval, "{case}");
                assert_eq!(e.sent(), [SUBMIT, tool], "{case}: sent before the user agreed");
                assert!(matches!(e.approve(&facts.approval_id.unwrap()), ExecOutcome::Executed(_)), "{case}");
                assert_eq!(e.sent(), [SUBMIT, tool, SUBMIT], "{case}");
            }
        }
    }
}

/// The same for a correction of an earlier separate operation, whichever
/// approval of the action the next declaration names; and for a correction
/// that reported an error, which may have taken effect in part.
#[test]
fn a_correction_of_a_separate_operation_holds_the_next_one() {
    use hatch_tools::operation::{SEPARATE_FROM_ARG, SEPARATE_OPERATIONS_ENV};
    std::env::set_var(SEPARATE_OPERATIONS_ENV, "1");
    for last in [Reply::Lost, Reply::Refused] {
        let e = env(true, &[Reply::Booked, Reply::Lost, last]);
        let first = e.book(SUBMIT, json!({"slot": "A"}));
        let args = json!({"slot": "A", SEPARATE_FROM_ARG: first});
        let (_, facts) = e.call_from("chat:s1", "turn-2", SUBMIT, args.clone());
        let separate = facts.approval_id.expect("it waits for the user");
        e.approve(&separate);
        e.queue().reconcile(&separate, false, "not booked", &now()).unwrap();
        let open = e.book(RESUBMIT, json!({"slot": "A", "corrects_approval": separate}));
        assert_eq!(e.sent(), [SUBMIT, SUBMIT, RESUBMIT]);
        e.assert_held_from("api:s1", "turn-3", SUBMIT, args, &open, "the next one");
    }
}
