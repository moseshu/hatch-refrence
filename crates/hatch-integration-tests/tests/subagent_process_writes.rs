//! T09a across processes: a sub-agent's process has a database of its own,
//! yet its writes are admitted by the conversation it works for, and what it
//! was doing when it died is known to be unknown.

#[path = "subagent_process/common.rs"]
mod common;
use common::*;

use hatch_agent::{Agent, RunOptions, SessionStore};
use hatch_llm::ChatResponse;
use hatch_office::office_registry;
use hatch_policy::{
    ActionClass, ActionLedger, Approval, ApprovalQueue, ApprovalStatus, GrantStore, NewApproval, NewGrant,
};
use hatch_sandbox::{Limits, Sandbox, SandboxMode};
use hatch_tools::builtin::{add_general_tools, GeneralTools};
use hatch_tools::ws_exec::ExecPayload;
use hatch_tools::{write_gate, ExecCommandExecutor, Workspace};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Commands of the form `sh <file>` run without asking.
fn with_commands() -> Env {
    let mut e = env();
    let sandbox = Sandbox { mode: SandboxMode::None, helper: None, limits: Limits::default(), max_output: 1024 };
    e.exec = e.exec.clone().with(Arc::new(ExecCommandExecutor { sandbox: Arc::new(sandbox) }));
    let grant = NewGrant {
        class: ActionClass::ExecCommand,
        recipients: vec!["sh *".into()],
        max_uses: None,
        allow_when_tainted: true,
        expires_at: None,
        note: String::new(),
    };
    GrantStore::new(&e.db).add(&grant, &hatch_core::time::now()).unwrap();
    e
}

fn session(e: &Env) -> String {
    SessionStore::new(&e.db).create("t", &hatch_core::time::now()).unwrap()
}

/// One turn of `session` whose sub-agent, a process, runs `command`.
fn delegate(e: &Env, session: &str, command: &str) {
    let script = write_script(
        e._dir.path(),
        "commands.json",
        json!([
            {"tool_calls": [{"id": "c1", "name": "shell_run", "arguments": {"command": command}}]},
            {"text": "Reported."}
        ]),
    );
    let _guard = ScriptGuard::set(&script);
    // The history holds the delegations of earlier turns.
    let delegated = AtomicBool::new(false);
    let router = model(move |_| {
        if !delegated.swap(true, Ordering::SeqCst) {
            ChatResponse::calls(vec![call("p1", "delegate", json!({"task": "run it", "type": "execute"}))])
        } else {
            ChatResponse::text("Reported.")
        }
    });
    let general = GeneralTools {
        workspace: Some(Workspace::new(&e.project).unwrap()),
        web_fetch: false,
        search_backend: None,
        max_command_timeout_secs: 60,
    };
    let tools = add_general_tools(office_registry(), &general);
    let agent = Agent {
        db: &e.db,
        router: &router,
        tools: &tools,
        executors: &e.exec,
        gate: &e.gate,
        config: proc_config(e, 60),
    };
    agent.run(session, "run it", &hatch_core::time::now(), RunOptions::default()).unwrap();
}

/// A command the conversation of `origin` ran in the project, with no word
/// of how it ended.
fn left_open(e: &Env, origin: &str) -> String {
    let now = hatch_core::time::now();
    let payload = ExecPayload {
        root: e.project.clone(),
        cwd: String::new(),
        command: "sh earlier.sh".into(),
        timeout_secs: 60,
    };
    let payload = serde_json::to_value(payload).unwrap();
    let place = write_gate::place_of(&e.exec, "exec_command", ActionClass::ExecCommand, &payload).unwrap();
    let q = ApprovalQueue::new(&e.db);
    let new = NewApproval {
        idempotency_key: "earlier".into(),
        kind: "exec_command".into(),
        class: ActionClass::ExecCommand,
        title: "earlier".into(),
        preview: "sh earlier.sh".into(),
        payload,
        reasons: vec![],
        origin: origin.into(),
        turn_id: String::new(),
        ttl: chrono::Duration::hours(1),
    };
    let id = q.submit(&new, &now).unwrap().id().to_string();
    q.decide(&id, true, "ok", &now).unwrap();
    ActionLedger::new(&e.db).begin("earlier", "exec_command", &now).unwrap();
    q.record_write_place(&id, &place, &now).unwrap();
    q.mark_needs_review(&id, "cut off", &now).unwrap();
    id
}

/// The approvals sub-agents asked for or used.
fn of_children(e: &Env) -> Vec<Approval> {
    let all = ApprovalQueue::new(&e.db).list(None).unwrap();
    all.into_iter().filter(|a| a.origin.starts_with("subagent:")).collect()
}

fn command(e: &Env, name: &str, text: &str) -> String {
    std::fs::write(e.project.join(name), text).unwrap();
    format!("sh {name}")
}

#[test]
fn a_child_process_is_held_by_what_its_conversation_left_open() {
    for same in [true, false] {
        let e = with_commands();
        let (mine, other) = (session(&e), session(&e));
        let open = left_open(&e, &format!("chat:{}", if same { &mine } else { &other }));
        let write = command(&e, "mark.sh", "echo once >> marks.txt\n");
        delegate(&e, &mine, &write);

        let marks = std::fs::read_to_string(e.project.join("marks.txt")).unwrap_or_default();
        let asked = of_children(&e);
        assert_eq!(asked.len(), 1, "same={same}: {asked:?}");
        if same {
            assert_eq!(marks, "", "it ran unasked");
            assert_eq!(asked[0].status, ApprovalStatus::Pending);
            assert!(asked[0].reasons.iter().any(|r| r.contains(&open)), "{:?}", asked[0].reasons);
        } else {
            assert_eq!(marks, "once\n");
            assert_eq!(asked[0].status, ApprovalStatus::Executed);
        }
        assert!(no_subagent_process());
    }
}

/// The process dies while its command runs, so it never reports. The
/// conversation still learns that something may have been done, and does not
/// have another sub-agent do it once more.
#[cfg(target_os = "linux")]
#[test]
fn what_a_dying_child_process_was_doing_is_not_done_again() {
    let e = with_commands();
    let s = session(&e);
    let dies = command(
        &e,
        "dies.sh",
        "echo once >> marks.txt\n\
         p=$$\n\
         while [ \"$p\" -gt 1 ]; do\n\
           if grep -q __subagent-run /proc/$p/cmdline; then kill -9 $p; exit; fi\n\
           p=$(sed -n 's/^PPid:[^0-9]*//p' /proc/$p/status)\n\
         done\n",
    );
    delegate(&e, &s, &dies);
    let marks = || std::fs::read_to_string(e.project.join("marks.txt")).unwrap_or_default();
    assert_eq!(marks(), "once\n");
    let first = of_children(&e);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].status, ApprovalStatus::NeedsReview, "{first:?}");

    let again = command(&e, "again.sh", "echo twice >> marks.txt\n");
    delegate(&e, &s, &again);
    assert_eq!(marks(), "once\n", "done again unasked");
    let waits: Vec<Approval> = of_children(&e).into_iter().filter(|a| a.status == ApprovalStatus::Pending).collect();
    assert_eq!(waits.len(), 1);
    assert!(waits[0].reasons.iter().any(|r| r.contains(&first[0].id)), "{:?}", waits[0].reasons);
    assert!(no_subagent_process());
}
