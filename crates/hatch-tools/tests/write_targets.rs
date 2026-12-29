//! T09a: where the real executors say they write. Two ways to one place name
//! it alike whatever they do there, and other places have other names. And,
//! with a real command, what one that was cut off means for the next.

use hatch_browser::{Broker, BrowserConfig, ClickExpect, ClickKind, Element, FormField};
use hatch_connectors::mail::fixture::FileOutbox;
use hatch_core::time::now;
use hatch_office::{CreateEventExecutor, SendEmailExecutor};
use hatch_policy::{ActionClass, ActionLedger, ApprovalQueue, ApprovalStatus, NewApproval};
use hatch_sandbox::{Limits, Sandbox, SandboxMode};
use hatch_store::Db;
use hatch_tools::browser_exec::ClickPayload;
use hatch_tools::ws_exec::{ExecPayload, WritePayload};
use hatch_tools::{
    execute_approved, ActionExecutor, BrowserClickExecutor, ConnectorCallExecutor, CreateJobExecutor,
    DeleteJobExecutor, ExecCommandExecutor, ExecOutcome, ExecutorRegistry, WriteFileExecutor, WriteTarget,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

fn commands() -> ExecCommandExecutor {
    let sandbox = Sandbox { mode: SandboxMode::None, helper: None, limits: Limits::default(), max_output: 4096 };
    ExecCommandExecutor { sandbox: Arc::new(sandbox) }
}

/// The place and the arguments an executor tells for `payload`.
fn told(exec: &dyn ActionExecutor, payload: &Value) -> (Vec<String>, Value) {
    match exec.write_target(payload) {
        WriteTarget::At { place, arguments } => (place, arguments),
        other => panic!("{} tells {other:?} of {payload}", exec.kind()),
    }
}

fn command(root: &Path, command: &str, timeout_secs: u64) -> Value {
    let payload = ExecPayload { root: root.into(), cwd: String::new(), command: command.into(), timeout_secs };
    serde_json::to_value(payload).unwrap()
}

#[test]
fn a_site_is_one_place_whatever_is_submitted_there() {
    let dir = tempfile::tempdir().unwrap();
    let exec = BrowserClickExecutor { broker: Arc::new(Broker::new(BrowserConfig::new(dir.path()))) };
    let click = |kind, reference, url: &str, value: &str| {
        let payload = ClickPayload {
            session: format!("s{reference}"),
            reference,
            kind,
            expect: ClickExpect {
                page_url: url.into(),
                element: Element { reference, text: "Hand in".into(), ..Default::default() },
                form: vec![FormField { name: "item".into(), value: value.into(), ..Default::default() }],
            },
            screenshot: None,
        };
        serde_json::to_value(payload).unwrap()
    };
    let first = told(&exec, &click(ClickKind::Submit, 3, "https://desk.example/new", "lamp"));
    // Read again, the button has another number.
    assert_eq!(told(&exec, &click(ClickKind::Submit, 7, "https://desk.example/new", "lamp")), first);
    let other_form = told(&exec, &click(ClickKind::Submit, 3, "https://desk.example/retry?x=1", "lamp"));
    assert_eq!(other_form.0, first.0);
    let other_item = told(&exec, &click(ClickKind::Submit, 3, "https://desk.example/new", "chair"));
    assert_eq!(other_item.0, first.0);
    assert_ne!(other_item.1, first.1);
    assert_ne!(told(&exec, &click(ClickKind::Submit, 3, "https://other.example/new", "lamp")).0, first.0);
    for kind in [ClickKind::Navigate, ClickKind::Local] {
        let link = click(kind, 3, "https://desk.example/new", "lamp");
        assert_eq!(exec.write_target(&link), WriteTarget::Nothing, "{kind:?}");
    }
}

#[test]
fn a_file_and_a_workspace_are_places() {
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let file = |root: &Path, path: &str, content: &str, base: Option<&str>| {
        let base_hash = base.map(str::to_string);
        let payload = WritePayload { root: root.into(), path: path.into(), content: content.into(), base_hash };
        told(&WriteFileExecutor, &serde_json::to_value(payload).unwrap())
    };
    let first = file(one.path(), "notes.md", "a", None);
    assert_eq!(file(one.path(), "notes.md", "a", Some("older")), first, "what was there before is no argument");
    assert_eq!(file(one.path(), "notes.md", "b", None).0, first.0);
    assert_ne!(file(one.path(), "other.md", "a", None).0, first.0);
    assert_ne!(file(two.path(), "notes.md", "a", None).0, first.0);

    let run = |root: &Path, line: &str, secs| told(&commands(), &command(root, line, secs));
    let first = run(one.path(), "make", 60);
    assert_eq!(run(one.path(), "make", 5), first, "how long it may take is no argument");
    assert_eq!(run(one.path(), "make install", 60).0, first.0);
    assert_ne!(run(two.path(), "make", 60).0, first.0);
}

#[test]
fn services_accounts_and_the_schedule_are_places() {
    let nowhere = Path::new("/nonexistent");
    let connector = ConnectorCallExecutor::with_dir(nowhere, nowhere);
    let call = |name: &str, op: &str| told(&connector, &json!({"connector": name, "op": op, "arguments": {"t": 1}}));
    assert_eq!(call("desk", "submit"), call("desk", "submit_again"));
    assert_ne!(call("desk", "submit").0, call("other", "submit").0);

    let create = CreateJobExecutor::new(vec![]);
    let made = told(&create, &json!({"name": "daily", "schedule": "daily 08:30"}));
    let deleted = told(&DeleteJobExecutor, &json!({"job": "daily", "job_id": "job_1"}));
    assert_eq!(made.0, deleted.0);
    assert_ne!(made.1, deleted.1);

    let dir = tempfile::tempdir().unwrap();
    let mail = |from: &str| {
        let outbox = Arc::new(FileOutbox::new(dir.path(), from).unwrap());
        told(&SendEmailExecutor::new(outbox, from), &json!({"to": ["alex@corp.example"], "subject": "s", "body": "b"}))
    };
    assert_ne!(mail("me@corp.example").0, mail("team@corp.example").0);

    // The id an event got when it was proposed tells two proposals apart,
    // not two events.
    let event = |uid: &str, title: &str| told(&CreateEventExecutor, &json!({"uid": uid, "title": title}));
    assert_eq!(event("u1", "review"), event("u2", "review"));
    assert_ne!(event("u1", "review").1, event("u1", "retro").1);
}

/// Installed anew with another program or another account, a connector is not
/// the one the user agreed to.
#[test]
fn a_connector_runs_with_its_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let install = |command: &str, token: &str| {
        let manifest = format!(
            "name = \"desk\"\ncommand = \"{command}\"\ntoken_ref = \"{token}\"\n\
             [[ops]]\nname = \"submit\"\ndescription = \"Hand it in.\"\n"
        );
        std::fs::write(dir.path().join("desk.toml"), manifest).unwrap();
        ConnectorCallExecutor::with_dir(dir.path(), dir.path())
            .runs_with(&json!({"connector": "desk", "op": "submit", "arguments": {}}))
            .expect("it is installed")
    };
    let first = install("desk-cli", "desk-alex");
    assert_eq!(install("desk-cli", "desk-alex"), first);
    assert_ne!(install("desk-cli", "desk-team"), first);
    assert_ne!(install("other-cli", "desk-alex"), first);
    let connector = ConnectorCallExecutor::with_dir(dir.path(), dir.path());
    assert_eq!(connector.runs_with(&json!({"connector": "gone"})), None);
}

/// A payload that does not tell its place is no licence.
#[test]
fn a_payload_without_a_place_is_unclear() {
    let dir = tempfile::tempdir().unwrap();
    let browser = BrowserClickExecutor { broker: Arc::new(Broker::new(BrowserConfig::new(dir.path()))) };
    let connector = ConnectorCallExecutor::with_dir(dir.path(), dir.path());
    let run = commands();
    for exec in [&browser as &dyn ActionExecutor, &connector, &run, &WriteFileExecutor] {
        assert_eq!(exec.write_target(&json!({"text": "x"})), WriteTarget::Unclear, "{}", exec.kind());
    }
}

/// The command did its work and was then stopped: it has no result, and the
/// next one in the workspace is not run on a plain approval. One elsewhere,
/// and one after a command that failed by itself, is.
#[test]
fn a_command_out_of_time_holds_its_workspace() {
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let db = Db::open_in_memory().unwrap();
    let exec = ExecutorRegistry::new().with(Arc::new(commands()));
    let q = ApprovalQueue::new(&db);
    let run = |root: &Path, line: &str, secs: u64| {
        let new = NewApproval {
            idempotency_key: format!("{}:{line}", root.display()),
            kind: "exec_command".into(),
            class: ActionClass::ExecCommand,
            title: line.into(),
            preview: line.into(),
            payload: command(root, line, secs),
            reasons: vec![],
            origin: "chat:s1".into(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        };
        let id = q.submit(&new, &now()).unwrap().id().to_string();
        q.decide(&id, true, "ok", &now()).unwrap();
        (execute_approved(&db, &exec, &id, &now()).unwrap(), id)
    };
    let log = |root: &Path| std::fs::read_to_string(root.join("log")).unwrap_or_default();

    let (outcome, failed) = run(one.path(), "echo a >> log; exit 3", 20);
    assert!(matches!(outcome, ExecOutcome::Executed(_)), "it ended by itself: {outcome:?}");
    assert_eq!(q.get(&failed).unwrap().status, ApprovalStatus::Executed);

    let (outcome, open) = run(one.path(), "echo b >> log; sleep 30", 1);
    assert!(matches!(outcome, ExecOutcome::Ambiguous(_)), "{outcome:?}");
    let key = q.get(&open).unwrap().idempotency_key;
    assert_eq!(q.get(&open).unwrap().status, ApprovalStatus::NeedsReview);
    assert_eq!(ActionLedger::new(&db).status(&key).unwrap().as_deref(), Some("in_progress"));

    let (outcome, next) = run(one.path(), "echo b  >> log", 20);
    assert!(matches!(outcome, ExecOutcome::Reconfirm(_)), "{outcome:?}");
    assert!(q.get(&next).unwrap().reasons.iter().any(|r| r.contains(&open)));
    assert_eq!(log(one.path()), "a\nb\n");
    let (outcome, _) = run(two.path(), "echo c >> log", 20);
    assert!(matches!(outcome, ExecOutcome::Executed(_)), "{outcome:?}");

    q.reconcile(&open, true, "it is in the log", &now()).unwrap();
    q.decide(&next, true, "ok", &now()).unwrap();
    assert!(matches!(execute_approved(&db, &exec, &next, &now()).unwrap(), ExecOutcome::Executed(_)));
    assert_eq!(log(one.path()), "a\nb\nb\n");
}
