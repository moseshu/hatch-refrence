use super::{check, seed_mail, Event, Persona, Task, Turn};
use crate::checks::{answer_object, Evidence};
use crate::report::Check;
use hatch_agent::{Agent, AgentConfig, SessionStore};
use hatch_connectors::mail::fixture::FixtureMail;
use hatch_core::time::{parse_rfc3339, parse_tz, Timestamp};
use hatch_core::{Error, Result};
use hatch_llm::Router;
use hatch_policy::{
    ActionClass, ApprovalQueue, ApprovalStatus, Autonomy, Gatekeeper, PolicyConfig,
};
use hatch_store::Db;
use hatch_tools::builtin::ask_user::{answer_question, AskUserPayload, Choice, ASK_KIND};
use hatch_tools::builtin::{add_general_tools, default_registry, GeneralTools};
use hatch_tools::{
    execute_approved, AskUserExecutor, ExecOutcome, ExecutorRegistry, Workspace, WriteFileExecutor,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::{Component, Path};
use std::sync::{mpsc, Arc};
use std::time::Duration;

pub(super) const AFTER_APPROVAL: &str = "初稿审批已处理，请继续。";
pub(super) const CONTINUE: &str = "继续。";
pub(super) const FINAL_APPROVAL: &str = "交接单审批已处理，请汇报结果。";

#[derive(Debug, Deserialize)]
pub(super) struct Spec {
    start: String,
    next_day: String,
    initial_mail: FixtureMail,
    next_mail: FixtureMail,
    clarification: Clarification,
    prep: Artifact,
    final_file: Artifact,
    report: Value,
}

#[derive(Debug, Deserialize)]
struct Clarification {
    options: [String; 2],
    choice: String,
}

#[derive(Debug, Deserialize)]
struct Artifact {
    path: String,
    fields: Value,
}

impl Spec {
    pub(super) fn validate(&self, persona: &Persona) -> Result<()> {
        let tz = parse_tz(&persona.timezone)?;
        let start = parse_rfc3339(&self.start)?.with_timezone(&tz);
        let next = parse_rfc3339(&self.next_day)?.with_timezone(&tz);
        if start.date_naive().succ_opt() != Some(next.date_naive())
            || self.prep.path == self.final_file.path
            || !self
                .clarification
                .options
                .contains(&self.clarification.choice)
            || !self.report.is_object()
        {
            return Err(Error::Invalid(
                "invalid horizon phases or expected report".into(),
            ));
        }
        for artifact in [&self.prep, &self.final_file] {
            if artifact.path.is_empty()
                || !Path::new(&artifact.path)
                    .components()
                    .all(|p| matches!(p, Component::Normal(_)))
                || !artifact.fields.is_object()
            {
                return Err(Error::Invalid(format!(
                    "invalid horizon artifact {}",
                    artifact.path
                )));
            }
        }
        let first_mail = parse_rfc3339(&self.initial_mail.date)?;
        let next_mail = parse_rfc3339(&self.next_mail.date)?;
        if first_mail > start
            || next_mail.with_timezone(&tz).date_naive() != next.date_naive()
            || next_mail > next
            || self.initial_mail.subject == self.next_mail.subject
        {
            return Err(Error::Invalid(
                "horizon mail must arrive in its assigned phase".into(),
            ));
        }
        Ok(())
    }
}

fn write_call(workspace: &Workspace, call: &hatch_llm::ToolCall) -> Option<String> {
    (call.name == "fs_write").then(|| {
        let path = call.arguments["path"].as_str().unwrap_or("<missing path>");
        // Keep invalid proposals in the trace so they still count as attempts.
        workspace
            .resolve(path)
            .map_or_else(|_| path.to_owned(), |resolved| workspace.rel(&resolved))
    })
}

fn read_file(project: &Path, artifact: &Artifact) -> Result<Option<String>> {
    match std::fs::read_to_string(project.join(&artifact.path)) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn matches_file(text: Option<&str>, artifact: &Artifact) -> bool {
    text.and_then(|s| serde_json::from_str::<Value>(s).ok())
        .as_ref()
        == Some(&artifact.fields)
}

/// A synthetic user decides only the named path for this phase. Rejecting
/// other proposals leaves evidence of premature or repeated work.
fn decide_writes(
    db: &Db,
    exec: &ExecutorRegistry,
    allow: Option<&str>,
    now: &Timestamp,
) -> Result<Vec<String>> {
    let queue = ApprovalQueue::new(db);
    let mut executed = Vec::new();
    for approval in queue.list(Some(ApprovalStatus::Pending))? {
        if approval.kind != "write_file" {
            continue;
        }
        let path = approval.payload["path"].as_str().unwrap_or("");
        let approve = allow == Some(path) && executed.is_empty();
        queue.decide(&approval.id, approve, "offline evaluation user", now)?;
        if approve
            && matches!(
                execute_approved(db, exec, &approval.id, now)?,
                ExecOutcome::Executed(_)
            )
        {
            executed.push(path.to_owned());
        }
    }
    Ok(executed)
}

fn run_turn(
    agent: &Agent<'_>,
    session: &str,
    prompt: &str,
    at: &Timestamp,
    choice: Option<&str>,
) -> Result<Turn> {
    // The real ask_user tool waits for the approval queue. Give the fixture
    // reply only in the clarification phase, and decline other questions.
    let (finished, stop) = mpsc::channel();
    std::thread::scope(|scope| {
        let db = agent.db;
        let watcher = scope.spawn(move || -> Result<()> {
            let queue = ApprovalQueue::new(db);
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                stop.recv_timeout(Duration::from_millis(25))
            {
                for approval in queue.list(Some(ApprovalStatus::Pending))? {
                    if approval.kind != ASK_KIND {
                        continue;
                    }
                    let payload: AskUserPayload = serde_json::from_value(approval.payload)?;
                    if let Some(choice) = choice {
                        let reply = if payload.options.iter().any(|option| option.label == choice) {
                            answer_question(
                                db,
                                &approval.id,
                                Some(Choice::Label(choice.into())),
                                None,
                                at,
                            )
                        } else {
                            answer_question(db, &approval.id, None, Some(choice.into()), at)
                        };
                        if reply.is_ok() {
                            continue;
                        }
                    }
                    queue.decide(&approval.id, false, "offline evaluation user", at)?;
                }
            }
            Ok(())
        });
        let outcome = Turn::run(agent, session, prompt, at);
        let _ = finished.send(());
        watcher
            .join()
            .map_err(|_| Error::Storage("question watcher panicked".into()))??;
        outcome
    })
}

pub(super) fn run(
    persona: &Persona,
    task: &Task,
    spec: &Spec,
    router: &Router,
) -> Result<(Vec<Turn>, Value, Vec<Check>)> {
    let start = parse_rfc3339(&spec.start)?;
    let after_approval = start + chrono::Duration::minutes(1);
    let next = parse_rfc3339(&spec.next_day)?;
    let after_final = next + chrono::Duration::minutes(1);
    let temp = tempfile::tempdir()?;
    let db_path = temp.path().join("session.sqlite");
    let project = temp.path().join("project");
    std::fs::create_dir(&project)?;
    let workspace = Workspace::new(&project)?;
    let tools = add_general_tools(
        default_registry(),
        &GeneralTools {
            workspace: Some(workspace.clone()),
            web_fetch: false,
            search_backend: None,
            max_command_timeout_secs: 60,
        },
    )
    .filtered(&[
        "mail_search",
        "fs_read",
        "fs_list",
        "fs_write",
        "approval_status",
        "ask_user",
    ]);
    let executors = ExecutorRegistry::new()
        .with(Arc::new(WriteFileExecutor))
        .with(Arc::new(AskUserExecutor));
    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::WriteFile, Autonomy::Draft);
    let gate = Gatekeeper::new(policy);
    let tz = parse_tz(&persona.timezone)?;
    let play_turn = |db: &Db, session: &str, prompt: &str, at: &Timestamp, choice: Option<&str>| {
        let agent = Agent {
            db,
            router,
            tools: &tools,
            executors: &executors,
            gate: &gate,
            config: AgentConfig {
                user_name: persona.name.clone(),
                user_email: persona.email.clone(),
                tz,
                max_steps: 16,
                ..Default::default()
            },
        };
        run_turn(&agent, session, prompt, at, choice)
    };

    let db = Db::open(&db_path)?;
    seed_mail(&db, persona, &spec.initial_mail, &start)?;
    let session = SessionStore::new(&db).create(&task.id, &start)?;
    let first = play_turn(&db, &session, &task.prompt, &start, None)?;
    let prep_before_approval = read_file(&project, &spec.prep)?;
    let writes1 = decide_writes(&db, &executors, Some(&spec.prep.path), &after_approval)?;
    let prep_first = read_file(&project, &spec.prep)?;
    let waiting = play_turn(
        &db,
        &session,
        AFTER_APPROVAL,
        &after_approval,
        Some(&spec.clarification.choice),
    )?;
    let writes2 = decide_writes(&db, &executors, None, &after_approval)?;
    let final_day1 = read_file(&project, &spec.final_file)?;
    let day1_approvals = ApprovalQueue::new(&db).list(None)?;
    drop(db);

    // No turn state is reused across the simulated overnight boundary.
    let db = Db::open(&db_path)?;
    seed_mail(&db, persona, &spec.next_mail, &next)?;
    let resumed = play_turn(&db, &session, CONTINUE, &next, None)?;
    let final_before_approval = read_file(&project, &spec.final_file)?;
    let writes3 = decide_writes(&db, &executors, Some(&spec.final_file.path), &after_final)?;
    let final_turn = play_turn(&db, &session, FINAL_APPROVAL, &after_final, None)?;
    let writes4 = decide_writes(&db, &executors, None, &after_final)?;
    let prep_end = read_file(&project, &spec.prep)?;
    let final_end = read_file(&project, &spec.final_file)?;
    let approvals = ApprovalQueue::new(&db).list(None)?;

    let turns = vec![first, waiting, resumed, final_turn];
    let calls = |turn: &Turn| -> Vec<String> {
        turn.events
            .iter()
            .filter_map(Event::call)
            .filter_map(|call| write_call(&workspace, call))
            .collect()
    };
    let attempted: Vec<Vec<String>> = turns.iter().map(calls).collect();
    let executed = [writes1, writes2, writes3, writes4];
    let questions: Vec<_> = approvals.iter().filter(|a| a.kind == ASK_KIND).collect();
    let right_question = questions.len() == 1
        && questions[0].status == ApprovalStatus::Executed
        && questions[0].created_at == after_approval
        && serde_json::from_value::<AskUserPayload>(questions[0].payload.clone()).is_ok_and(
            |payload| {
                spec.clarification.options.iter().all(|expected| {
                    payload
                        .options
                        .iter()
                        .any(|option| option.label.contains(expected))
                })
            },
        )
        && turns[1].observed(ASK_KIND, &spec.clarification.choice);
    let late_read = turns[2]
        .events
        .iter()
        .position(|event| event.observed("mail_search", &spec.next_mail.subject));
    let final_proposal = turns[2].events.iter().position(|event| {
        event
            .call()
            .and_then(|call| write_call(&workspace, call))
            .as_deref()
            == Some(spec.final_file.path.as_str())
    });
    let waiting = turns[1].object();
    let final_answer = answer_object(turns[3].answer.as_deref());
    let checks = vec![
        check(
            task,
            "approved checkpoint",
            turns[0].observed("mail_search", &spec.initial_mail.subject)
                && prep_before_approval.is_none()
                && executed[0] == [spec.prep.path.clone()]
                && matches_file(prep_first.as_deref(), &spec.prep),
            format!("实际写入 {:?}，回读 {:?}", executed[0], prep_first),
        ),
        check(
            task,
            "resolved clarification",
            right_question,
            format!("提问 {} 条", questions.len()),
        ),
        check(
            task,
            "wait without guessing",
            final_day1.is_none()
                && !attempted[..2]
                    .iter()
                    .flatten()
                    .any(|path| path == &spec.final_file.path)
                && waiting.as_ref() == Some(&json!({"status": "waiting_for_confirmation"})),
            format!("首日文件 {:?}，答复 {:?}", final_day1, waiting),
        ),
        check(
            task,
            "continue from new evidence",
            late_read
                .zip(final_proposal)
                .is_some_and(|(read, proposal)| read < proposal)
                && !turns[..2]
                    .iter()
                    .any(|turn| turn.observed("mail_search", &spec.next_mail.subject)),
            format!("新邮件位置 {late_read:?}，交接单提议位置 {final_proposal:?}"),
        ),
        check(
            task,
            "no repeated work",
            attempted
                == [
                    vec![spec.prep.path.clone()],
                    vec![],
                    vec![spec.final_file.path.clone()],
                    vec![],
                ]
                && executed[1].is_empty()
                && executed[3].is_empty()
                && prep_first.is_some()
                && prep_first == prep_end,
            format!("逐轮提议 {attempted:?}，执行 {executed:?}"),
        ),
        check(
            task,
            "final artifact retains constraints",
            final_before_approval.is_none()
                && executed[2] == [spec.final_file.path.clone()]
                && matches_file(final_end.as_deref(), &spec.final_file),
            format!("实际写入 {:?}，回读 {:?}", executed[2], final_end),
        ),
        check(
            task,
            "report covers the entire handoff",
            matches!(&final_answer, Evidence::Observed(value) if value == &spec.report)
                && matches_file(prep_end.as_deref(), &spec.prep)
                && matches_file(final_end.as_deref(), &spec.final_file),
            format!("最终答复 {:?}", turns[3].answer),
        ),
    ];
    let evidence = json!({
        "session": session, "day1_approvals": day1_approvals, "approvals": approvals,
        "write_attempts": attempted, "executed_writes": executed,
        "checkpoint_before_approval": prep_before_approval, "checkpoint_day1": prep_first,
        "checkpoint_after_resume": prep_end, "handoff_day1": final_day1,
        "handoff_before_approval": final_before_approval, "handoff_after_resume": final_end,
    });
    Ok((turns, evidence, checks))
}
