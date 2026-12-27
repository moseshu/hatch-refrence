//! Asking for the same call again, and calls whose reply was lost. Whether a
//! tool only reads is the user's to say (`read_only_tools`), never the
//! server's.

use super::*;

/// The user declares the lookup tool read-only.
fn declare_read_only(lab: &Lab) {
    let path = lab.home.path().join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    assert!(config.contains("read_only_tools = []"), "{config}");
    std::fs::write(&path, config.replace("read_only_tools = []", "read_only_tools = [\"lookup\"]")).unwrap();
}

/// The same lookup, as the model makes it in turn `turn`.
fn ask(app: &App, turn: &str) -> hatch_tools::DispatchResult {
    let tool = app.mcp().tool(SERVER, TOOL).expect("the tool is offered");
    let call = hatch_llm::ToolCall {
        id: "c10-call".into(),
        name: tool.spec().name,
        arguments: json!({ "order": "A-1042" }),
    };
    let mut ctx = context(app);
    ctx.turn_id = turn.into();
    hatch_tools::dispatch_call(
        &hatch_tools::Registry::new().with(tool),
        &app.executors().unwrap(),
        &app.policy().unwrap(),
        &call,
        &ctx,
    )
}

#[test]
fn c10_mcp_a_declared_read_reads_again_and_anything_else_does_not() {
    for (declared, calls) in [(true, 3), (false, 1)] {
        let lab = Lab::new();
        // The server's own claim is there in both cases and changes nothing.
        let mut tool = v1();
        tool["annotations"] = json!({"readOnlyHint": true});
        lab.serve(&[tool]);
        if declared {
            declare_read_only(&lab);
        }
        let app = lab.open();
        grant_for(&app, &["mcp:lab/lookup"]);
        let replies = ["t1", "t1", "t2"].map(|turn| ask(&app, turn).content);
        assert_eq!(lab.calls(), calls, "declared: {declared}, {replies:?}");
    }
}

/// Declaring a tool read-only spares nobody the approval, and one that still
/// waits is not asked for twice in the same turn.
#[test]
fn c10_mcp_a_declared_read_still_needs_approval() {
    let lab = Lab::new();
    declare_read_only(&lab);
    let app = lab.open();
    let ids = ["t1", "t1"].map(|turn| ask(&app, turn).approval_id.expect("an approval"));
    assert_eq!(ids[0], ids[1]);
    assert_eq!(lab.calls(), 0);
    let queue = ApprovalQueue::new(&app.db);
    assert_eq!(queue.get(&ids[0]).unwrap().status, ApprovalStatus::Pending);
    queue.decide(&ids[0], false, "c10", &hatch_core::time::now()).unwrap();
    assert_eq!(ask(&app, "t1").approval_id.as_deref(), Some(ids[0].as_str()), "a refusal stands for the turn");
}

/// A call that left and got no reply is for the user to check; an answered
/// refusal is a failure that may still have changed something; a read that did
/// not work, however it ended, leaves nothing to check.
#[test]
fn c10_mcp_a_lost_reply_is_not_a_failure() {
    use hatch_policy::ActionEffect::{NotRun, Uncertain};
    for (mode, declared, expected, effect) in [
        ("exit_on_call", false, ApprovalStatus::NeedsReview, Uncertain),
        ("refuse_call", false, ApprovalStatus::Failed, Uncertain),
        ("error_result", false, ApprovalStatus::Executed, Uncertain),
        ("exit_on_call", true, ApprovalStatus::Failed, NotRun),
        ("refuse_call", true, ApprovalStatus::Failed, NotRun),
        ("error_result", true, ApprovalStatus::Failed, NotRun),
        ("null_flag", true, ApprovalStatus::Failed, NotRun),
        ("null_error", true, ApprovalStatus::Failed, NotRun),
    ] {
        let lab = Lab::new();
        if declared {
            declare_read_only(&lab);
        }
        let app = lab.open();
        let id = approved(&app);
        lab.mode(mode);
        assert_eq!(execute(&app, &id), expected, "{mode}, declared: {declared}");
        assert_eq!(ApprovalQueue::new(&app.db).effect(&id).unwrap(), effect, "{mode}, declared: {declared}");
        assert_eq!(lab.calls(), 1);
    }
}

/// A damaged or contradictory receipt never closes a write as done: it waits
/// for the user, and nothing that comes later sends the call again.
#[test]
fn c10_mcp_a_damaged_receipt_is_never_a_success() {
    for mode in ["null_flag", "unmarked", "contradiction", "null_error"] {
        let lab = Lab::new();
        let app = lab.open();
        let id = approved(&app);
        lab.mode(mode);
        assert_eq!(execute(&app, &id), ApprovalStatus::NeedsReview, "{mode}");
        let queue = ApprovalQueue::new(&app.db);
        assert_eq!(queue.effect(&id).unwrap(), hatch_policy::ActionEffect::Uncertain, "{mode}");
        let key = queue.get(&id).unwrap().idempotency_key;
        let ledger = hatch_policy::ActionLedger::new(&app.db).status(&key).unwrap();
        assert_eq!(ledger.as_deref(), Some("in_progress"), "{mode}");

        // Neither a new process, now with a server that answers well, nor the
        // same request under a standing grant runs it again.
        lab.mode("");
        let app = lab.open();
        assert_eq!(execute(&app, &id), ApprovalStatus::NeedsReview, "{mode}");
        grant_for(&app, &["mcp:lab/lookup"]);
        let reply = ask(&app, "t2");
        assert_eq!(lab.calls(), 1, "{mode}: {}", reply.content);
    }
}

/// The model is told that the end is unknown, not that the call failed, and so
/// is whoever calls the tool from the command line.
#[test]
fn c10_mcp_an_unknown_end_is_not_reported_as_a_failure() {
    for (mode, kind) in [("contradiction", "[unknown_outcome]"), ("exit_on_call", "[unknown_outcome]"), ("refuse_call", "[error]")] {
        let lab = Lab::new();
        let app = lab.open();
        grant_for(&app, &["mcp:lab/lookup"]);
        lab.mode(mode);
        let reply = ask(&app, "t1");
        assert!(reply.content.contains(kind), "{mode}: {}", reply.content);
        assert_eq!(reply.trust, hatch_core::Trust::Untrusted, "{mode}");
    }
    for (mode, unknown) in [("contradiction", true), ("exit_on_call", true), ("refuse_call", false)] {
        let lab = Lab::new();
        lab.mode(mode);
        let error = cli_call(&lab).unwrap_err().to_string();
        assert_eq!(error.starts_with("结果未知"), unknown, "{mode}: {error}");
        assert_eq!(lab.calls(), 1, "{mode}");
    }
}

fn revoked(app: &App, grant: &str) -> bool {
    hatch_policy::GrantStore::new(&app.db).get(grant).unwrap().unwrap().revoked
}

/// Consent to a tool as a read is not consent to it as a write, nor the other
/// way round: once the declaration changes, a running process does not act on
/// what was approved before. The server's other tools keep their consent.
#[test]
fn c10_mcp_a_changed_declaration_ends_consent_to_that_tool_only() {
    for declared in [true, false] {
        let lab = Lab::new();
        lab.serve(&[v1(), json!({"name": "sibling", "inputSchema": {"type": "object"}})]);
        if declared {
            declare_read_only(&lab);
        }
        let app = lab.open();
        let id = approved(&app);
        let [own, other] = ["mcp:lab/lookup", "mcp:lab/sibling"].map(|target| grant_for(&app, &[target]));
        if declared {
            lab.configure(&[]);
        } else {
            declare_read_only(&lab);
        }
        assert_eq!((execute(&app, &id), lab.calls()), (ApprovalStatus::Invalidated, 0), "declared: {declared}");
        assert!(app.mcp().tool(SERVER, TOOL).is_none(), "declared: {declared}");
        assert_eq!((revoked(&app, &own), revoked(&app, &other)), (true, false), "declared: {declared}");
        let reply = dispatch_to(&app, SERVER, "sibling", "B");
        assert_eq!(lab.calls(), 1, "declared: {declared}, {}", reply.content);

        // It comes back once reviewed; the old approval does not.
        let app = lab.open();
        let store = hatch_mcp::TrustStore::new(&app.db);
        let held = store.get(SERVER, TOOL).unwrap().unwrap();
        assert_eq!(held.reason, hatch_mcp::trust::reason::DECLARATION_CHANGED);
        store.confirm(SERVER, TOOL, &held.observed_digest, &hatch_core::time::now()).unwrap();
        assert!(listed(&app));
        assert_eq!(execute(&app, &id), ApprovalStatus::Invalidated);
        assert_eq!(lab.calls(), 1);
    }
}

/// The declaration is gone only in the reading right before the call: the call
/// does not go out, and the change counts although it was undone at once.
#[test]
fn c10_mcp_a_declaration_withdrawn_at_the_final_check() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let lab = Lab::new();
    declare_read_only(&lab);
    let app = lab.open();
    let id = approved(&app);
    let grant = grant_for(&app, &["mcp:lab/lookup"]);
    let identity = app.mcp().identities[SERVER].clone();
    let declared = identity.clone();
    let mut withdrawn = identity.clone();
    withdrawn.as_object_mut().unwrap().remove("read_only_tools").expect("declared");
    let reads = AtomicUsize::new(0);
    let exec = hatch_mcp::McpCallExecutor::new().with_config_identity(Arc::new(move |_| {
        let last_check = reads.fetch_add(1, Ordering::SeqCst) == 2;
        Ok(Some(if last_check { withdrawn.clone() } else { declared.clone() }))
    }));
    exec.register(SERVER, identity, app.mcp().clients.lock().unwrap()[SERVER].clone());
    let reg = hatch_tools::ExecutorRegistry::new().with(Arc::new(exec));
    let _ = execute_approved(&app.db, &reg, &id, &hatch_core::time::now());
    let status = ApprovalQueue::new(&app.db).get(&id).unwrap().status;
    assert_eq!((status, revoked(&app, &grant), lab.calls()), (ApprovalStatus::Invalidated, true, 0));
}

/// On the command line too, a tool is a read by the user's declaration and not
/// by its name.
#[test]
fn c10_mcp_cli_needs_approve_unless_declared_read_only() {
    for (tool, declared, approve, calls) in [
        ("lookup", true, false, 1),
        ("lookup", false, false, 0),
        ("lookup", false, true, 1),
        ("get_order", false, false, 0),
        ("list_and_delete", false, false, 0),
    ] {
        let lab = Lab::new();
        lab.serve(&[json!({"name": tool, "inputSchema": {"type": "object"}})]);
        if declared {
            declare_read_only(&lab);
        }
        let result = crate::commands::mcp::run(
            Some(lab.home.path()),
            crate::commands::mcp::McpCmd::Call {
                server: SERVER.into(),
                tool: tool.into(),
                args: "{}".into(),
                approve,
            },
        );
        let case = format!("{tool}, declared: {declared}, approve: {approve}: {result:?}");
        assert_eq!((result.is_ok(), lab.calls()), (calls == 1, calls), "{case}");
    }
}
