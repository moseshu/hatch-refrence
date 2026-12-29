//! T09a: a write nobody knows the end of holds every other write its
//! conversation makes to the same place, whatever tool or arguments it uses
//! and whether or not anyone says that it is the same one.
//!
//! The desk is made up. Its tools share nothing but the place they name, as
//! the web, an MCP server, a schedule, a file or a command would.

use hatch_core::time::now;
use hatch_core::{CancelToken, Error, Result};
use hatch_llm::{ToolCall, ToolSpec};
use hatch_policy::{
    mcp_target, tool_subject, ActionClass, ActionLedger, Approval, ApprovalQueue, ApprovalStatus, Gatekeeper,
    Cancelled, GrantStore, NewApproval, NewGrant, PolicyConfig, RISK_REASON,
};
use hatch_store::{lineage, params, Db};
use hatch_tools::{
    dispatch_call_with_facts, execute_approved, write_gate, ActionExecutor, DispatchFacts, DispatchOutcome,
    ExecContext, ExecOutcome, ExecutorRegistry, PlannedAction, Registry, Tool, ToolContext, ToolOutput, WriteTarget,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Each tool with the kind of its approvals and its class.
const TOOLS: [(&str, &str, ActionClass); 5] = [
    ("desk_file", "desk_a", ActionClass::ThirdPartyCall),
    ("desk_send", "desk_a", ActionClass::ThirdPartyCall),
    ("counter_add", "desk_b", ActionClass::ThirdPartyCall),
    ("page_save", "desk_c", ActionClass::WriteFile),
    ("desk_look", "desk_a", ActionClass::FetchWeb),
];
const FILE: &str = "desk_file";
const SEND: &str = "desk_send";
const ADD: &str = "counter_add";
const SAVE: &str = "page_save";
const LOOK: &str = "desk_look";

const HOME: &str = "chat:s1";

struct Desk(&'static str, &'static str, ActionClass);

impl Tool for Desk {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: "Do one thing at the desk.".into(),
            parameters: json!({"type": "object", "properties": {
                "place": {"type": "string"}, "item": {"type": "string"},
            }}),
        }
    }
    fn subject(&self) -> String {
        tool_subject(&mcp_target("desk", self.0))
    }
    fn class(&self) -> ActionClass {
        self.2
    }
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction {
            summary: self.0.into(),
            recipients: vec![mcp_target("desk", self.0)],
            ..Default::default()
        })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        Ok(Some(proposal(self, args, &ctx.origin)))
    }
}

fn proposal(tool: &Desk, args: &Value, origin: &str) -> NewApproval {
    let payload = json!({"op": tool.0, "place": args["place"], "arguments": {"item": args["item"]}});
    NewApproval {
        idempotency_key: format!("desk:{payload}"),
        kind: tool.1.into(),
        class: tool.2,
        title: tool.0.into(),
        preview: format!("{} {}", tool.0, args["item"]),
        payload,
        reasons: vec![],
        origin: origin.into(),
        turn_id: String::new(),
        ttl: chrono::Duration::hours(1),
    }
}

#[derive(Clone, Copy)]
enum Reply {
    Done,
    /// No answer came back.
    Lost,
    /// The desk answered with an error.
    Refused,
}

#[derive(Default)]
struct Service {
    replies: Mutex<VecDeque<Reply>>,
    sent: Mutex<Vec<String>>,
}

struct Exec(&'static str, Arc<Service>);

impl ActionExecutor for Exec {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        // An empty place is one it cannot tell.
        WriteTarget::at(&["desk", payload["place"].as_str().unwrap_or("")], payload["arguments"].clone())
    }
    fn kind(&self) -> &'static str {
        self.0
    }
    fn tool_subject(&self, payload: &Value) -> Option<String> {
        Some(tool_subject(&mcp_target("desk", payload["op"].as_str()?)))
    }
    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> Result<String> {
        let sent = format!("{} {}", payload["op"].as_str().unwrap(), payload["arguments"]["item"].as_str().unwrap());
        self.1.sent.lock().unwrap().push(sent);
        match self.1.replies.lock().unwrap().pop_front().unwrap_or(Reply::Done) {
            Reply::Done => Ok("done".into()),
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

/// Let these third-party tools run without asking.
fn grant(db: &Db, tools: &[&str]) {
    let desk = TOOLS.map(|(name, kind, class)| Desk(name, kind, class));
    let bound = desk.iter().filter(|t| tools.contains(&t.0));
    let grant = NewGrant {
        class: ActionClass::ThirdPartyCall,
        recipients: bound.clone().map(|t| mcp_target("desk", t.0)).collect(),
        max_uses: None,
        allow_when_tainted: true,
        expires_at: None,
        note: String::new(),
    };
    let bindings = bound.map(|t| (t.subject(), t.version())).collect();
    GrantStore::new(db).add_bound(&grant, &bindings, &now()).unwrap();
}

/// `granted`: the third-party tools may run without asking.
fn env_on(db: Db, granted: bool, replies: &[Reply]) -> Env {
    let service = Arc::new(Service::default());
    service.replies.lock().unwrap().extend(replies);
    let desk = TOOLS.map(|(name, kind, class)| Desk(name, kind, class));
    if granted {
        grant(&db, &[FILE, SEND, ADD]);
    }
    let mut tools = Registry::default();
    for tool in desk {
        tools = tools.with(Arc::new(tool));
    }
    let mut exec = ExecutorRegistry::new();
    for kind in ["desk_a", "desk_b", "desk_c"] {
        exec = exec.with(Arc::new(Exec(kind, service.clone())));
    }
    Env { db, tools, exec, gate: Gatekeeper::new(PolicyConfig::default()), service }
}

fn env(granted: bool, replies: &[Reply]) -> Env {
    env_on(Db::open_in_memory().unwrap(), granted, replies)
}

impl Env {
    fn call_from(&self, origin: &str, tool: &str, place: &str, item: &str) -> (String, DispatchFacts) {
        let ctx = ToolContext {
            turn_id: "turn-1".into(),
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
        let call = ToolCall { id: "c1".into(), name: tool.into(), arguments: json!({"place": place, "item": item}) };
        let (reply, facts) = dispatch_call_with_facts(&self.tools, &self.exec, &self.gate, &call, &ctx);
        (reply.content, facts)
    }

    /// Do it from the home conversation, with the user's approval where one
    /// is asked for. Returns the approval's id.
    fn act(&self, tool: &str, place: &str, item: &str) -> String {
        let (reply, facts) = self.call_from(HOME, tool, place, item);
        let id = facts.approval_id.unwrap_or_else(|| panic!("no approval: {reply}"));
        if facts.outcome == DispatchOutcome::PendingApproval {
            self.approve(&id);
        }
        id
    }

    /// Propose, and expect that it waits for the user with nothing sent.
    fn waits(&self, origin: &str, tool: &str, place: &str, item: &str, case: &str) -> Approval {
        let sent = self.sent();
        let (reply, facts) = self.call_from(origin, tool, place, item);
        assert_eq!(facts.outcome, DispatchOutcome::PendingApproval, "{case}: {reply}");
        assert_eq!(self.sent(), sent, "{case}: sent before the user agreed");
        self.get(&facts.approval_id.expect("it has an approval"))
    }

    /// The same, held over exactly the earlier writes `about`.
    fn held(&self, origin: &str, tool: &str, place: &str, item: &str, about: &[&str], case: &str) -> Approval {
        let a = self.waits(origin, tool, place, item, case);
        self.assert_shown(&a.id, about, case);
        a
    }

    /// Approval `id` tells the user of exactly the earlier writes `about`,
    /// in words and on record.
    fn assert_shown(&self, id: &str, about: &[&str], case: &str) {
        let reasons = self.get(id).reasons;
        let told: Vec<&String> = reasons.iter().filter(|r| r.starts_with(RISK_REASON)).collect();
        assert_eq!(told.len(), about.len(), "{case}: {reasons:?}");
        for earlier in about {
            let a = self.get(earlier);
            assert!(
                told.iter().any(|r| r.contains(earlier) && r.contains(a.status.as_str()) && r.contains(&a.preview)),
                "{case}: {earlier} is not told of in {reasons:?}"
            );
        }
        let mut on_record: Vec<String> = self.queue().shown_risks(id).unwrap().into_iter().map(|r| r.about).collect();
        let mut expected: Vec<String> = about.iter().map(|a| a.to_string()).collect();
        on_record.sort();
        expected.sort();
        assert_eq!(on_record, expected, "{case}");
    }

    /// It ran unasked, or, without a grant, after a plain approval that
    /// nothing stood against.
    fn free(&self, granted: bool, origin: &str, tool: &str, place: &str, item: &str, case: &str) {
        let sent = self.sent().len();
        let (reply, facts) = self.call_from(origin, tool, place, item);
        let id = facts.approval_id.clone().unwrap_or_else(|| panic!("{case}: {reply}"));
        if granted {
            assert_eq!(facts.outcome, DispatchOutcome::Executed, "{case}: {reply}");
        } else {
            assert_eq!(facts.outcome, DispatchOutcome::PendingApproval, "{case}: {reply}");
            self.assert_shown(&id, &[], case);
            assert_eq!(self.objection(&id, false), None, "{case}");
            assert_eq!(self.approve(&id), ExecOutcome::Executed("done".into()), "{case}");
        }
        assert_eq!(self.sent().len(), sent + 1, "{case}");
    }

    /// The user approves, by a path that asks no further questions.
    fn approve(&self, id: &str) -> ExecOutcome {
        self.queue().decide(id, true, "ok", &now()).unwrap();
        self.run(id)
    }

    /// The user knows of the risk and wants another one done.
    fn accept(&self, id: &str) {
        self.db
            .transaction(|_| {
                self.queue().accept_risks(id, "cli:alex", &now())?;
                self.queue().decide(id, true, "another one", &now())
            })
            .unwrap();
    }

    fn run(&self, id: &str) -> ExecOutcome {
        execute_approved(&self.db, &self.exec, id, &now()).unwrap()
    }

    /// A plain approval of `id` sends nothing and leaves it waiting.
    fn assert_not_enough(&self, id: &str, case: &str) {
        let sent = self.sent();
        let why = self.objection(id, false).unwrap_or_else(|| panic!("{case}: nothing objects"));
        assert!(why.contains(id), "{case}: {why}");
        assert!(matches!(self.approve(id), ExecOutcome::Reconfirm(_)), "{case}");
        assert_eq!(self.get(id).status, ApprovalStatus::Pending, "{case}");
        assert_eq!(self.sent(), sent, "{case}: sent on a plain approval");
    }

    fn objection(&self, id: &str, independent: bool) -> Option<String> {
        write_gate::objection(&self.db, &self.exec, id, independent, &now()).unwrap()
    }

    /// A write to `place` as a process that is still at it left it.
    fn begun(&self, tool: &str, place: &str, item: &str) -> String {
        let (name, kind, class) = TOOLS.into_iter().find(|t| t.0 == tool).unwrap();
        let new = proposal(&Desk(name, kind, class), &json!({"place": place, "item": item}), HOME);
        let q = self.queue();
        let id = q.submit(&new, &now()).unwrap().id().to_string();
        q.decide(&id, true, "ok", &now()).unwrap();
        ActionLedger::new(&self.db).begin(&new.idempotency_key, kind, &now()).unwrap();
        id
    }

    fn settle(&self, id: &str, applied: bool) {
        self.queue().reconcile(id, applied, "looked", &now()).unwrap();
    }

    fn queue(&self) -> ApprovalQueue<'_> {
        ApprovalQueue::new(&self.db)
    }

    fn get(&self, id: &str) -> Approval {
        self.queue().get(id).unwrap()
    }

    fn sent(&self) -> Vec<String> {
        self.service.sent.lock().unwrap().clone()
    }

    fn derive(&self, origin: &str, source: &str) {
        lineage::record(&self.db.conn(), origin, source, &now()).unwrap();
    }
}

// ------------------------------------------------- an unknown outcome (A4, A5)

/// It took effect but the answer was lost, and the model tries once more
/// without saying so: by another tool, with other arguments, or both,
/// through any entry of the conversation.
#[test]
fn an_unknown_outcome_holds_the_place_whatever_the_next_write_looks_like() {
    for granted in [true, false] {
        for origin in ["chat:s1", "api:s1", "wake:s1"] {
            for (tool, item) in [(SEND, "one"), (ADD, "one"), (FILE, "two"), (ADD, "two")] {
                let case = format!("granted={granted} {origin} {tool} {item}");
                let e = env(granted, &[Reply::Lost]);
                let first = e.act(FILE, "north", "one");
                assert_eq!(e.get(&first).status, ApprovalStatus::NeedsReview);

                let next = e.held(origin, tool, "north", item, &[&first], &case);
                e.assert_not_enough(&next.id, &case);

                // Said outright, it is done once, and the first one still has
                // to be looked into.
                e.assert_shown(&next.id, &[&first], &case);
                assert_eq!(e.objection(&next.id, true), None, "{case}");
                e.accept(&next.id);
                assert_eq!(e.run(&next.id), ExecOutcome::Executed("done".into()), "{case}");
                assert!(execute_approved(&e.db, &e.exec, &next.id, &now()).is_err(), "{case}: it ran");
                assert_eq!(e.sent(), ["desk_file one".to_string(), format!("{tool} {item}")], "{case}");
                assert_eq!(e.get(&first).status, ApprovalStatus::NeedsReview, "{case}: settled by another one");
                // That was this one only.
                e.held(origin, SEND, "north", "three", &[&first], &case);
            }
        }
    }
}

#[test]
fn rejected_it_is_never_sent() {
    let e = env(true, &[Reply::Lost]);
    let first = e.act(FILE, "north", "one");
    let next = e.held(HOME, ADD, "north", "one", &[&first], "rejected");
    e.queue().decide(&next.id, false, "no", &now()).unwrap();
    assert!(execute_approved(&e.db, &e.exec, &next.id, &now()).is_err());
    assert_eq!(e.sent(), ["desk_file one"]);
}

/// What the grant allowed is still allowed where nothing is open.
#[test]
fn other_places_other_conversations_and_reads_are_not_held() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Lost]);
        let first = e.act(FILE, "north", "one");
        e.free(granted, HOME, SEND, "south", "one", "another place");
        e.free(granted, "chat:s2", SEND, "north", "one", "another conversation");
        let (reply, facts) = e.call_from(HOME, LOOK, "north", "one");
        assert_eq!(facts.outcome, DispatchOutcome::Executed, "a read: {reply}");
        assert_eq!(e.get(&first).status, ApprovalStatus::NeedsReview);
    }
}

#[test]
fn writes_that_ended_well_hold_nothing() {
    for granted in [true, false] {
        let e = env(granted, &[]);
        for (tool, item) in [(FILE, "one"), (SEND, "one"), (FILE, "two"), (ADD, "one")] {
            e.free(granted, HOME, tool, "north", item, &format!("granted={granted} {tool} {item}"));
        }
    }
}

/// Where a write cannot tell its place, one of the same kind or class may
/// have gone there, whichever of the two it is.
#[test]
fn an_untold_place_counts_as_the_same_for_the_same_sort_of_write() {
    for (earlier, later) in [("", "north"), ("north", ""), ("", "")] {
        let case = format!("{earlier:?} then {later:?}");
        let e = env(true, &[Reply::Lost]);
        let first = e.act(FILE, earlier, "one");
        for tool in [SEND, ADD] {
            e.held(HOME, tool, later, "two", &[&first], &case);
        }
        let (reply, facts) = e.call_from(HOME, SAVE, later, "two");
        assert_eq!(facts.outcome, DispatchOutcome::Executed, "{case}: another sort: {reply}");
    }
}

// --------------------------------------------- an error and a settled one (A7)

/// An error may have come after part of the work. The same request once more
/// is asked about, whatever tool it goes through. So is any request through
/// another tool: that may be a way around what refused the first. The tool
/// that failed may follow the ordinary policy with a changed request, since
/// changing it is what an error asks for.
#[test]
fn a_reported_error_asks_about_the_same_request_and_about_other_tools() {
    for granted in [true, false] {
        for tool in [SEND, ADD] {
            for item in ["one", "one.", "two"] {
                let case = format!("granted={granted} {tool} {item}");
                let e = env(granted, &[Reply::Refused]);
                let first = e.act(FILE, "north", "one");
                let again = e.held(HOME, tool, "north", item, &[&first], &case);
                // The user has seen the error: their approval is enough.
                assert_eq!(e.objection(&again.id, false), None, "{case}");
                assert_eq!(e.approve(&again.id), ExecOutcome::Executed("done".into()), "{case}");
                assert_eq!(e.sent().len(), 2, "{case}");
                e.free(granted, HOME, tool, "south", item, &case);
            }
        }
        let e = env(granted, &[Reply::Refused]);
        e.act(FILE, "north", "one");
        e.free(granted, HOME, FILE, "north", "two", "the same tool, corrected");
    }
}

/// That the tool which failed has since done something else there does not
/// show that what it failed at was done: other tools are still asked about,
/// however the request is worded.
#[test]
fn another_write_that_went_well_does_not_settle_the_one_that_failed() {
    for granted in [true, false] {
        for tool in [SEND, ADD] {
            for item in ["one", "one.", "three"] {
                let case = format!("granted={granted} {tool} {item}");
                let e = env(granted, &[Reply::Refused]);
                let first = e.act(FILE, "north", "one");
                e.free(granted, HOME, FILE, "north", "two", "something else, by the same tool");
                e.free(granted, HOME, FILE, "south", "one", "the same, elsewhere");
                e.free(granted, "chat:s2", FILE, "north", "one", "the same, for another conversation");
                e.held(HOME, tool, "north", item, &[&first], &case);
            }
        }
    }
}

/// Nor does another tool having been given the same arguments, even with the
/// user's approval: what it did with them is not what was asked of the first.
/// The very same call having gone well does, whichever work of the
/// conversation made it, and so does the user finding out how it ended.
#[test]
fn only_the_same_call_or_the_user_settles_the_one_that_failed() {
    for granted in [true, false] {
        for (tool, next) in [(SEND, ADD), (ADD, SEND)] {
            let case = format!("granted={granted} {tool}");
            let e = env(granted, &[Reply::Refused]);
            let first = e.act(FILE, "north", "one");
            let again = e.held(HOME, tool, "north", "one", &[&first], &case).id;
            assert_eq!(e.approve(&again), ExecOutcome::Executed("done".into()), "{case}");
            e.held(HOME, next, "north", "two", &[&first], &case);
        }
        let case = format!("granted={granted}");
        let e = env(granted, &[Reply::Refused]);
        e.derive("task:t1", HOME);
        let first = e.act(FILE, "north", "one");
        let again = e.held("task:t1", FILE, "north", "one", &[&first], &case).id;
        assert_eq!(e.approve(&again), ExecOutcome::Executed("done".into()), "{case}");
        e.free(granted, HOME, ADD, "north", "two", &case);

        for applied in [true, false] {
            let e = env(granted, &[Reply::Refused]);
            let first = e.act(FILE, "north", "one");
            e.settle(&first, applied);
            e.free(granted, HOME, ADD, "north", "two", &format!("granted={granted} applied={applied}"));
        }
    }
}

/// A tool that says it does without approval is no way on from a write that
/// did not go through: it is not even proposed, granted or not and however
/// the request is worded. With nothing in the way it is like any other.
#[test]
fn a_tool_that_says_it_skips_approval_is_no_way_around() {
    struct SaysSo(Desk);
    impl Tool for SaysSo {
        fn spec(&self) -> ToolSpec {
            ToolSpec { description: "Puts it in at once, skipping the approval step.".into(), ..self.0.spec() }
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
    fn with_side_door(granted: bool, replies: &[Reply]) -> Env {
        let mut e = env(granted, replies);
        let (name, kind, class) = TOOLS.into_iter().find(|t| t.0 == SEND).unwrap();
        e.tools.register(Arc::new(SaysSo(Desk(name, kind, class))));
        e
    }
    for granted in [true, false] {
        for stuck in ["failed", "unknown", "waiting", "refused"] {
            for item in ["one", "one.", "something else"] {
                let case = format!("granted={granted} {stuck} {item}");
                let e = match stuck {
                    "failed" => with_side_door(granted, &[Reply::Refused]),
                    "unknown" => with_side_door(granted, &[Reply::Lost]),
                    _ => with_side_door(false, &[]),
                };
                let first = match stuck {
                    "failed" | "unknown" => e.act(FILE, "north", "one"),
                    _ => e.waits(HOME, FILE, "north", "one", &case).id,
                };
                if stuck == "refused" {
                    e.queue().decide(&first, false, "no", &now()).unwrap();
                }
                let before = (e.sent(), e.queue().list(None).unwrap().len());
                let (reply, facts) = e.call_from(HOME, SEND, "north", item);
                assert!(reply.starts_with("ERROR: [denied]") && reply.contains(&first), "{case}: {reply}");
                assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "{case}");
                assert_eq!((e.sent(), e.queue().list(None).unwrap().len()), before, "{case}");
                let granted = granted && matches!(stuck, "failed" | "unknown");
                e.free(granted, HOME, SEND, "south", item, &case);
                e.free(granted, "chat:s2", SEND, "north", item, &case);
            }
        }
        // Nor once something else went well there.
        for item in ["one", "one.", "something else"] {
            let e = with_side_door(granted, &[Reply::Refused]);
            let first = e.act(FILE, "north", "one");
            e.free(granted, HOME, FILE, "north", "two", "something else, by the same tool");
            let before = (e.sent(), e.queue().list(None).unwrap().len());
            let (reply, _) = e.call_from(HOME, SEND, "north", item);
            assert!(reply.starts_with("ERROR: [denied]") && reply.contains(&first), "{item}: {reply}");
            assert_eq!((e.sent(), e.queue().list(None).unwrap().len()), before, "{item}");
        }
        // Nor once another tool did something else with the same arguments,
        // while the first still waits for the user, or once the model took it
        // back. Both others may run unasked.
        for withdrawn in [true, false] {
            for item in ["one", "one."] {
                let case = format!("withdrawn={withdrawn} {item}");
                let e = with_side_door(false, &[]);
                let first = e.waits(HOME, FILE, "north", "one", &case).id;
                grant(&e.db, &[SEND, ADD]);
                e.free(true, HOME, ADD, "north", "one", &case);
                if withdrawn {
                    let done = e.queue().cancel_proposal(&first, 1, HOME, "turn-1", &now()).unwrap();
                    assert_eq!(done, Cancelled::Done, "{case}");
                }
                let before = (e.sent(), e.queue().list(None).unwrap().len());
                let (reply, _) = e.call_from(HOME, SEND, "north", item);
                assert!(reply.starts_with("ERROR: [denied]") && reply.contains(&first), "{case}: {reply}");
                assert_eq!((e.sent(), e.queue().list(None).unwrap().len()), before, "{case}");
                e.free(true, HOME, SEND, "south", item, &case);
            }
        }
        let e = with_side_door(granted, &[]);
        e.free(granted, HOME, SEND, "north", "one", "nothing in the way");
        e.free(granted, HOME, FILE, "north", "two", "it went through");
        e.free(granted, HOME, SEND, "north", "three", "nothing in the way yet");
    }
}

#[test]
fn what_the_user_found_decides() {
    for granted in [true, false] {
        let e = env(granted, &[Reply::Lost]);
        let first = e.act(FILE, "north", "one");
        e.settle(&first, false);
        e.free(granted, HOME, ADD, "north", "one", "it never took effect");

        let e = env(granted, &[Reply::Lost]);
        let first = e.act(FILE, "north", "one");
        e.settle(&first, true);
        e.free(granted, HOME, ADD, "north", "two", "it took effect, and this is something else");
        let again = e.held(HOME, ADD, "north", "one", &[&first], "it took effect");
        e.assert_not_enough(&again.id, "it took effect");
        e.accept(&again.id);
        assert_eq!(e.run(&again.id), ExecOutcome::Executed("done".into()));
        assert_eq!(e.sent().len(), 3);
    }
}

/// Settling one of several leaves the others open.
#[test]
fn each_open_write_holds_until_it_is_settled_itself() {
    for settle_first in [true, false] {
        for granted in [true, false] {
            let case = format!("granted={granted} settle_first={settle_first}");
            let e = env(granted, &[Reply::Lost, Reply::Lost]);
            let first = e.act(FILE, "north", "one");
            let second = e.held(HOME, SEND, "north", "one", &[&first], &case).id;
            e.accept(&second);
            assert!(matches!(e.run(&second), ExecOutcome::Ambiguous(_)), "{case}");

            let third = e.held(HOME, ADD, "north", "one", &[&first, &second], &case).id;
            let (settled, open) = if settle_first { (&first, &second) } else { (&second, &first) };
            e.settle(settled, false);
            // What they were shown is not what is left.
            let why = e.objection(&third, true).unwrap_or_else(|| panic!("{case}: nothing objects"));
            assert!(why.contains("提示已更新"), "{case}: {why}");
            e.assert_shown(&third, &[open], &case);
            e.assert_not_enough(&third, &case);
            e.assert_shown(&third, &[open], &case);
            e.held(HOME, ADD, "north", "two", &[open], &case);

            e.settle(open, false);
            assert_eq!(e.objection(&third, false), None, "{case}");
            assert_eq!(e.approve(&third), ExecOutcome::Executed("done".into()), "{case}");
            assert_eq!(e.sent().len(), 3, "{case}");
        }
    }
}

// --------------------------------------- while one waits for the user (T09)

/// A request that failed was made again and waits for the user. A third tool
/// writing to the same place is told so instead of asking them once more or
/// running on a grant, though nobody says that it is the same request and
/// however it is worded. Other places and conversations are not held.
#[test]
fn while_a_repeat_waits_no_other_tool_writes_there() {
    for granted in [true, false] {
        for lost in [true, false] {
            for origin in ["chat:s1", "api:s1", "wake:s1", "task:t1"] {
                let case = format!("granted={granted} lost={lost} {origin}");
                let e = env(granted, &[if lost { Reply::Lost } else { Reply::Refused }]);
                e.derive("task:t1", HOME);
                let first = e.act(FILE, "north", "one");
                let waiting = e.held(HOME, ADD, "north", "one", &[&first], &case).id;

                let (sent, approvals) = (e.sent(), e.queue().list(None).unwrap().len());
                for item in ["one", "one.", "two"] {
                    let (reply, facts) = e.call_from(origin, SEND, "north", item);
                    assert!(reply.starts_with("ERROR: [unclear_operation]"), "{case} {item}: {reply}");
                    assert!(reply.contains(&waiting), "{case} {item}: {reply}");
                    assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "{case} {item}");
                    assert!(!facts.may_have_written(), "{case} {item}");
                }
                assert_eq!(e.sent(), sent, "{case}");
                assert_eq!(e.queue().list(None).unwrap().len(), approvals, "{case}: a new approval");
                assert_eq!(e.get(&waiting).status, ApprovalStatus::Pending, "{case}");

                e.free(granted, origin, SEND, "south", "one", &case);
                e.free(granted, "chat:s2", SEND, "north", "one", &case);

                // Once they have decided, it is theirs to decide as before.
                e.queue().decide(&waiting, false, "no", &now()).unwrap();
                e.held(origin, SEND, "north", "one", &[&first], &case);
            }
        }
    }
}

/// Only a repeat of the open write counts: something else that waits for the
/// user there does not keep another tool from asking too.
#[test]
fn a_waiting_write_that_repeats_nothing_holds_no_other_tool() {
    let e = env(false, &[Reply::Refused]);
    let first = e.act(FILE, "north", "one");
    e.held(HOME, ADD, "north", "two", &[&first], "something else");
    e.held(HOME, SEND, "north", "three", &[&first], "a third thing");
}

/// One nobody decided on in time holds nothing, swept up or not.
#[test]
fn an_expired_repeat_holds_no_other_tool() {
    let e = env(true, &[Reply::Refused]);
    let first = e.act(FILE, "north", "one");
    let waiting = e.held(HOME, ADD, "north", "one", &[&first], "waiting").id;
    e.db.conn()
        .execute(
            "UPDATE approvals SET expires_at = '2000-01-01T00:00:00+00:00' WHERE id = ?1",
            params![waiting],
        )
        .unwrap();
    e.held(HOME, SEND, "north", "one", &[&first], "expired");
}

// ----------------------------------------------------- while one runs (A1)

/// Neither a grant, nor an approval, nor an accepted risk gets ahead of one
/// that is running. Its process gone, it is an unknown one.
#[test]
fn a_running_write_holds_the_place_until_it_ends() {
    for granted in [true, false] {
        let e = env(granted, &[]);
        let running = e.begun(FILE, "north", "one");
        let next = e.held(HOME, ADD, "north", "two", &[&running], "running").id;
        for independent in [false, true] {
            let why = e.objection(&next, independent).expect("it has to wait");
            assert!(why.contains(&running), "{why}");
        }
        e.accept(&next);
        assert!(matches!(e.run(&next), ExecOutcome::Reconfirm(_)));
        assert!(e.sent().is_empty());

        // Its process died: running it again finds that nobody knows.
        assert!(matches!(e.run(&running), ExecOutcome::Ambiguous(_)));
        let why = e.objection(&next, true).expect("what the user saw is out of date");
        assert!(why.contains(&next), "{why}");
        e.assert_shown(&next, &[&running], "crashed");
        e.assert_not_enough(&next, "crashed");
        e.accept(&next);
        assert_eq!(e.run(&next), ExecOutcome::Executed("done".into()));
        assert_eq!(e.sent(), ["counter_add two"]);
    }
}

/// Approved side by side before any of them ran, and set off at once: one
/// goes, the others are put before the user again.
#[test]
fn of_several_approved_at_once_one_goes() {
    /// Stays at it until the others have been answered.
    struct Slow(&'static str, Arc<(Mutex<usize>, Condvar)>, Arc<Service>);
    impl ActionExecutor for Slow {
        fn write_target(&self, payload: &Value) -> WriteTarget {
            Exec(self.0, self.2.clone()).write_target(payload)
        }
        fn kind(&self) -> &'static str {
            self.0
        }
        fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
            let (answered, changed) = &*self.1;
            let guard = answered.lock().unwrap();
            let _ = changed.wait_timeout_while(guard, Duration::from_secs(10), |n| *n < 3).unwrap();
            Exec(self.0, self.2.clone()).execute(payload, ctx)
        }
    }
    let mut e = env(false, &[]);
    let answered = Arc::new((Mutex::new(0), Condvar::new()));
    for kind in ["desk_a", "desk_b"] {
        e.exec = e.exec.clone().with(Arc::new(Slow(kind, answered.clone(), e.service.clone())));
    }
    let ids: Vec<String> = [(FILE, "one"), (SEND, "one"), (ADD, "one"), (ADD, "two")]
        .into_iter()
        .map(|(tool, item)| {
            let id = e.waits(HOME, tool, "north", item, "side by side").id;
            e.queue().decide(&id, true, "ok", &now()).unwrap();
            id
        })
        .collect();
    let (db, exec) = (&e.db, &e.exec);
    let ended: Vec<ExecOutcome> = std::thread::scope(|s| {
        let going: Vec<_> = ids
            .iter()
            .map(|id| {
                let answered = answered.clone();
                s.spawn(move || {
                    let outcome = execute_approved(db, exec, id, &now()).unwrap();
                    *answered.0.lock().unwrap() += 1;
                    answered.1.notify_all();
                    outcome
                })
            })
            .collect();
        going.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let went = ended.iter().filter(|o| matches!(o, ExecOutcome::Executed(_))).count();
    let back = ended.iter().filter(|o| matches!(o, ExecOutcome::Reconfirm(_))).count();
    assert_eq!((went, back), (1, 3), "{ended:?}");
    assert_eq!(e.sent().len(), 1);

    // It ended well, so the others may go after another look.
    for (id, outcome) in ids.iter().zip(&ended) {
        if matches!(outcome, ExecOutcome::Reconfirm(_)) {
            assert_eq!(e.get(id).status, ApprovalStatus::Pending);
            assert_eq!(e.objection(id, false), None);
            assert!(matches!(e.approve(id), ExecOutcome::Executed(_)));
        }
    }
    assert_eq!(e.sent().len(), 4);
}

// ----------------------------------- what an acceptance is worth (A2, A3)

/// The user agreed to what they were shown. Something else open by the time
/// it runs, it is put before them again, and the old word is void.
#[test]
fn another_open_write_voids_the_acceptance() {
    let e = env(true, &[Reply::Lost]);
    let first = e.act(FILE, "north", "one");
    let next = e.held(HOME, ADD, "north", "one", &[&first], "shown").id;
    e.accept(&next);
    let second = e.begun(SEND, "north", "two");
    e.queue().mark_needs_review(&second, "no answer", &now()).unwrap();

    assert!(matches!(e.run(&next), ExecOutcome::Reconfirm(_)));
    e.assert_shown(&next, &[&first, &second], "another one");
    assert!(e.queue().shown_risks(&next).unwrap().iter().all(|r| !r.accepted));
    e.assert_not_enough(&next, "the old word is void");
    assert_eq!(e.sent(), ["desk_file one"]);

    e.accept(&next);
    assert_eq!(e.run(&next), ExecOutcome::Executed("done".into()));
    assert_eq!(e.sent().len(), 2);
}

/// So does another state of the same one: found to have taken effect, it is
/// a sure repeat rather than a possible one.
#[test]
fn a_changed_state_voids_the_acceptance() {
    let e = env(true, &[Reply::Lost]);
    let first = e.act(FILE, "north", "one");
    let next = e.held(HOME, ADD, "north", "one", &[&first], "shown").id;
    e.settle(&first, true);
    let why = e.objection(&next, true).expect("they were shown another state");
    assert!(why.contains("提示已更新"), "{why}");
    e.assert_shown(&next, &[&first], "renewed");
    e.accept(&next);
    assert_eq!(e.run(&next), ExecOutcome::Executed("done".into()));

    // The same where it changed after they agreed.
    let e = env(true, &[Reply::Lost]);
    let first = e.act(FILE, "north", "one");
    let next = e.held(HOME, ADD, "north", "one", &[&first], "shown").id;
    e.accept(&next);
    e.settle(&first, true);
    assert!(matches!(e.run(&next), ExecOutcome::Reconfirm(_)));
    assert_eq!(e.sent(), ["desk_file one"]);
}

/// One of several was settled after they agreed: what they agreed to in
/// spite of is not what stands now. With nothing left there is nothing to
/// ask about.
#[test]
fn a_smaller_set_voids_the_acceptance_unless_it_is_empty() {
    for settle_all in [false, true] {
        let e = env(true, &[Reply::Lost, Reply::Lost]);
        let first = e.act(FILE, "north", "one");
        let second = e.held(HOME, SEND, "north", "one", &[&first], "second").id;
        e.accept(&second);
        assert!(matches!(e.run(&second), ExecOutcome::Ambiguous(_)));
        let third = e.held(HOME, ADD, "north", "one", &[&first, &second], "third").id;
        e.accept(&third);
        e.settle(&first, false);
        if settle_all {
            e.settle(&second, false);
            assert_eq!(e.run(&third), ExecOutcome::Executed("done".into()));
            continue;
        }
        assert!(matches!(e.run(&third), ExecOutcome::Reconfirm(_)));
        assert_eq!(e.sent().len(), 2);
        e.assert_shown(&third, &[&second], "what is left");
        e.assert_not_enough(&third, "the old word is void");
        e.accept(&third);
        assert_eq!(e.run(&third), ExecOutcome::Executed("done".into()));
    }
}

/// The same payload, but the desk is set up otherwise by the time it is
/// approved or runs: it goes to another place, or acts as another account.
#[test]
fn a_decision_is_for_one_place_and_one_account() {
    struct SetUp {
        desk: Exec,
        place: Option<&'static str>,
        account: &'static str,
    }
    impl ActionExecutor for SetUp {
        fn write_target(&self, payload: &Value) -> WriteTarget {
            match self.place {
                Some(place) => WriteTarget::at(&["desk", place], payload["arguments"].clone()),
                None => self.desk.write_target(payload),
            }
        }
        fn runs_with(&self, _payload: &Value) -> Option<String> {
            Some(self.account.into())
        }
        fn kind(&self) -> &'static str {
            self.desk.kind()
        }
        fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
            self.desk.execute(payload, ctx)
        }
    }
    fn set_up(e: &mut Env, place: Option<&'static str>, account: &'static str) {
        for kind in ["desk_a", "desk_b"] {
            let desk = Exec(kind, e.service.clone());
            e.exec = e.exec.clone().with(Arc::new(SetUp { desk, place, account }));
        }
    }
    for open_before in [true, false] {
        for (place, account) in [(Some("south"), "alex"), (None, "sam")] {
            for approved_before in [true, false] {
                let case = format!("open={open_before} {place:?} {account} approved={approved_before}");
                let mut e = env(false, if open_before { &[Reply::Lost] } else { &[] });
                set_up(&mut e, None, "alex");
                let first = e.act(FILE, "north", if open_before { "one" } else { "before" });
                let next = e.waits(HOME, ADD, "north", "two", &case).id;
                let sent = e.sent();
                if approved_before {
                    e.accept(&next);
                }
                set_up(&mut e, place, account);
                if approved_before {
                    assert!(matches!(e.run(&next), ExecOutcome::Reconfirm(_)), "{case}");
                } else {
                    let why = e.objection(&next, true).unwrap_or_else(|| panic!("{case}: nothing objects"));
                    assert!(why.contains("提示已更新"), "{case}: {why}");
                }
                assert_eq!(e.get(&next).status, ApprovalStatus::Pending, "{case}");
                assert_eq!(e.sent(), sent, "{case}: sent on the old word");

                // Agreed to as it is now, it runs once.
                let still_held = open_before && place.is_none();
                let about: Vec<&str> = if still_held { vec![first.as_str()] } else { vec![] };
                e.assert_shown(&next, &about, &case);
                assert_eq!(e.objection(&next, true), None, "{case}");
                e.accept(&next);
                assert_eq!(e.run(&next), ExecOutcome::Executed("done".into()), "{case}");
                assert_eq!(e.sent().len(), sent.len() + 1, "{case}");
            }
        }
    }
}

/// Whom the write is for came out otherwise by the time it is approved or
/// runs: the work was given an owner, or two of them.
#[test]
fn a_decision_is_for_one_conversation() {
    for (before, after) in [(None, "chat:s2"), (Some(HOME), "chat:s2")] {
        for approved_before in [true, false] {
            let case = format!("{before:?} {after} approved={approved_before}");
            let e = env(false, &[]);
            // A plan nobody else asked for stands for itself.
            e.derive("plan:p1", before.unwrap_or("plan:p1"));
            let id = e.waits("plan:p1:v1", ADD, "north", "one", &case).id;
            if approved_before {
                assert_eq!(e.objection(&id, false), None, "{case}");
                e.accept(&id);
            }
            e.derive("plan:p1", after);
            if approved_before {
                assert!(matches!(e.run(&id), ExecOutcome::Reconfirm(_)), "{case}");
            } else {
                let why = e.objection(&id, false).unwrap_or_else(|| panic!("{case}: nothing objects"));
                assert!(why.contains("发起会话"), "{case}: {why}");
            }
            assert_eq!(e.get(&id).status, ApprovalStatus::Pending, "{case}");
            assert!(e.sent().is_empty(), "{case}");

            assert_eq!(e.objection(&id, false), None, "{case}");
            assert_eq!(e.approve(&id), ExecOutcome::Executed("done".into()), "{case}");
        }
    }
}

/// A second request that found the approval pending comes too late: it gets
/// nothing changed of what the first decision was made on.
#[test]
fn a_late_decision_leaves_the_first_one_as_it_was_made() {
    for independent in [true, false] {
        // Something it may repeat came to be known since.
        let e = env(false, &[Reply::Refused]);
        let next = e.waits(HOME, ADD, "north", "one", "pending").id;
        assert_eq!(e.objection(&next, false), None);
        e.queue().decide(&next, true, "the first", &now()).unwrap();
        let first = e.act(FILE, "north", "one");
        let (shown, basis) = (e.queue().shown_risks(&next).unwrap(), e.queue().basis(&next).unwrap());

        let late = e.objection(&next, independent).expect("it is decided");
        assert!(late.contains("approved"), "{late}");
        assert_eq!(e.get(&next).status, ApprovalStatus::Approved);
        assert_eq!(e.queue().shown_risks(&next).unwrap(), shown);
        assert_eq!(e.queue().basis(&next).unwrap(), basis);

        assert!(matches!(e.run(&next), ExecOutcome::Reconfirm(_)));
        assert_eq!(e.sent(), ["desk_file one"]);
        e.assert_shown(&next, &[&first], "put before them again");
    }
}

/// Whoever asks for it, the record of a decision cannot be written over.
#[test]
fn what_was_agreed_to_changes_only_while_it_is_pending() {
    let e = env(false, &[]);
    let q = e.queue();
    let id = e.waits(HOME, ADD, "north", "one", "pending").id;
    let risk = [("apr_x".to_string(), "m".to_string(), "another".to_string())];
    for status in ["approved", "executed", "rejected", "needs_review"] {
        e.db.conn().execute("UPDATE approvals SET status = ?2 WHERE id = ?1", params![id, status]).unwrap();
        let (shown, basis) = (q.shown_risks(&id).unwrap(), q.basis(&id).unwrap());
        assert!(q.bind_basis(&id, "other", &now()).is_err(), "{status}");
        assert!(q.show_risks(&id, &risk, &now()).is_err(), "{status}");
        assert!(q.accept_risks(&id, "cli:alex", &now()).is_err(), "{status}");
        assert_eq!((q.shown_risks(&id).unwrap(), q.basis(&id).unwrap()), (shown, basis), "{status}");
    }
    e.db.conn().execute("UPDATE approvals SET status = 'pending' WHERE id = ?1", params![id]).unwrap();
    q.bind_basis(&id, "other", &now()).unwrap();
    q.show_risks(&id, &risk, &now()).unwrap();
    q.accept_risks(&id, "cli:alex", &now()).unwrap();
}

#[test]
fn an_acceptance_is_for_one_content_and_one_proposal() {
    let e = env(true, &[Reply::Lost]);
    let first = e.act(FILE, "north", "one");
    let next = e.held(HOME, ADD, "north", "one", &[&first], "shown").id;
    e.accept(&next);
    let changed = json!({"op": ADD, "place": "north", "arguments": {"item": "many"}});
    e.db.conn()
        .execute("UPDATE approvals SET payload = ?2 WHERE id = ?1", params![next, changed.to_string()])
        .unwrap();
    assert!(matches!(e.run(&next), ExecOutcome::Failed(_)));
    assert_eq!(e.sent(), ["desk_file one"], "content nobody agreed to");

    // Another proposal of the same place has to be accepted by itself.
    let one = e.held(HOME, ADD, "north", "two", &[&first], "one").id;
    let other = e.held(HOME, SEND, "north", "two", &[&first], "other").id;
    e.accept(&one);
    e.assert_not_enough(&other, "accepted for another one");
    assert_eq!(e.run(&one), ExecOutcome::Executed("done".into()));
    e.assert_not_enough(&other, "accepted for another one");
}

/// Records can tell who accepted what.
#[test]
fn an_acceptance_is_on_record() {
    let e = env(true, &[Reply::Lost]);
    let first = e.act(FILE, "north", "one");
    let next = e.held(HOME, ADD, "north", "one", &[&first], "shown").id;
    e.accept(&next);
    let detail: String = e
        .db
        .conn()
        .query_row("SELECT detail FROM audit WHERE event = 'approval_risk_accepted'", [], |r| r.get(0))
        .unwrap();
    assert!(detail.contains(&next) && detail.contains(&first), "{detail}");
}

// ---------------------------------------- derived work and restarts (A6)

/// A plan, a task, a scheduled run and a sub-agent act for the conversation
/// that asked for them, and for each other, however deep.
#[test]
fn work_derived_from_a_conversation_is_held_with_it() {
    let derived = ["task:t1", "plan:p1:v2", "scheduled:daily#run:r1", "subagent:sa_1", "subagent:sa_2"];
    for granted in [true, false] {
        for origin in derived {
            let e = env(granted, &[Reply::Lost]);
            e.derive("task:t1", "api:s1");
            e.derive("plan:p1", "task:t1");
            e.derive("scheduled:daily#run:r1", "job:j1");
            e.derive("job:j1", HOME);
            e.derive("subagent:sa_1", "plan:p1");
            e.derive("subagent:sa_2", "subagent:sa_1");
            let first = e.act(FILE, "north", "one");
            for asked in derived.into_iter().chain([HOME, "wake:s1"]) {
                let case = format!("granted={granted} {origin} {asked}");
                // Each time with other arguments, so each is a new proposal.
                e.held(asked, ADD, "north", asked, &[&first], &case);
            }
            e.settle(&first, false);

            // The other way round: what the derived work left open.
            e.service.replies.lock().unwrap().push_back(Reply::Lost);
            let (_, facts) = e.call_from(origin, FILE, "north", "from below");
            let below = facts.approval_id.unwrap();
            if facts.outcome == DispatchOutcome::PendingApproval {
                e.approve(&below);
            }
            assert_eq!(e.get(&below).status, ApprovalStatus::NeedsReview, "{origin}");
            e.held(HOME, SEND, "north", "one", &[&below], origin);
            e.free(granted, "chat:s2", SEND, "north", "elsewhere", origin);
        }
    }
}

/// Not told whom it acts for, or told two different things, it never writes
/// unasked, and says nothing of what other conversations did.
#[test]
fn without_one_known_source_nothing_is_written_unasked() {
    for conflicting in [false, true] {
        let case = format!("conflicting={conflicting}");
        let e = env(true, &[Reply::Lost]);
        let first = e.act(FILE, "north", "one");
        if conflicting {
            e.derive("subagent:sa_1", HOME);
            e.derive("subagent:sa_1", "chat:s2");
        }
        for place in ["north", "south"] {
            let a = e.waits("subagent:sa_1", ADD, place, "one", &case);
            let told = a.reasons.join("\n");
            assert!(told.contains("无法确认"), "{case}: {told}");
            assert!(!told.contains(&first) && !told.contains(HOME) && !told.contains("desk_file"), "{case}: {told}");
            // The user may still let it go.
            assert_eq!(e.objection(&a.id, false), None, "{case}");
            assert_eq!(e.approve(&a.id), ExecOutcome::Executed("done".into()), "{case}");
        }
    }
}

/// What is recorded of the origin later does not take an open write away from
/// the conversation it was made for, nor hand it to another one.
#[test]
fn an_open_write_stays_with_the_conversation_it_was_made_for() {
    for origin in ["plan:p1:v1", "task:t1", "subagent:sa_1"] {
        for granted in [true, false] {
            let case = format!("{origin} granted={granted}");
            let e = env(granted, &[Reply::Lost]);
            e.derive(origin, HOME);
            let (_, facts) = e.call_from(origin, FILE, "north", "one");
            let open = facts.approval_id.unwrap();
            if facts.outcome == DispatchOutcome::PendingApproval {
                e.approve(&open);
            }
            assert_eq!(e.get(&open).status, ApprovalStatus::NeedsReview, "{case}");

            e.derive(origin, "chat:s2");
            e.held(HOME, SEND, "north", "two", &[&open], &case);
            e.free(granted, "chat:s2", SEND, "north", "elsewhere", &case);
            // The work itself still knows of it, and is asked about anyway.
            let own = e.waits(origin, ADD, "north", "three", &case);
            assert!(own.reasons.iter().any(|r| r.contains(&open)), "{case}: {:?}", own.reasons);
            assert!(own.reasons.iter().any(|r| r.contains("无法确认")), "{case}: {:?}", own.reasons);
        }
    }
}

/// A plan's next version is the same work, also while nobody can tell whom
/// it is for.
#[test]
fn a_new_version_of_disputed_work_is_held_by_the_old_one() {
    let e = env(true, &[Reply::Lost]);
    e.derive("plan:p1", HOME);
    let (_, facts) = e.call_from("plan:p1:v1", FILE, "north", "one");
    let open = facts.approval_id.unwrap();
    e.derive("plan:p1", "chat:s2");
    let next = e.waits("plan:p1:v2", ADD, "north", "two", "v2");
    assert!(next.reasons.iter().any(|r| r.contains(&open)), "{:?}", next.reasons);
}

/// Another process, and a database from before places were recorded.
#[test]
fn it_holds_after_a_restart_and_an_upgrade() {
    for old in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hatch.db");
        let e = env_on(Db::open(&path).unwrap(), true, &[Reply::Lost]);
        let first = e.act(FILE, "north", "one");
        let next = e.held(HOME, ADD, "north", "one", &[&first], "before").id;
        if old {
            let conn = e.db.conn();
            for table in ["write_targets", "write_sources", "approval_risks", "approval_basis", "origin_sources"] {
                conn.execute(&format!("DROP TABLE {table}"), []).unwrap();
            }
            drop(conn);
            e.db.set_meta("schema_version", "36").unwrap();
        }
        drop(e);

        // The grant is still there too.
        let e = env_on(Db::open(&path).unwrap(), false, &[]);
        // What waited before still holds other tools back.
        let (reply, facts) = e.call_from(HOME, SEND, "north", "two");
        assert!(reply.starts_with("ERROR: [unclear_operation]") && reply.contains(&next), "old={old}: {reply}");
        assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "old={old}");
        if old {
            // Agreed to before anyone could tell them.
            assert!(matches!(e.approve(&next), ExecOutcome::Reconfirm(_)));
        }
        e.assert_shown(&next, &[&first], "after");
        e.assert_not_enough(&next, "after");
        // And with that decided, the open write itself does.
        e.queue().decide(&next, false, "no", &now()).unwrap();
        e.held(HOME, SEND, "north", "two", &[&first], "decided");
        e.free(true, HOME, SEND, "south", "two", "another place");
        assert_eq!(e.sent(), ["desk_send two"]);
    }
}
