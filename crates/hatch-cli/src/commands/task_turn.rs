//! One bounded agent turn inside a durable step (P1, §9 task 3 /
//! §6.1 "有界 ReAct"): the unit bookkeeping a turn needs so a kill
//! mid-turn resumes from the recorded decision instead of
//! re-deciding — extracted from `task_gather.rs` (M0), shared by
//! the brief's gather turn and the generic ReAct runner.
//!
//! Shape: the caller builds the [`Agent`] (its own scripted model,
//! registry and prompt) and passes an `on_step_event` hook built
//! from [`record_turn_event`]; before starting it replays any unit
//! with pending calls ([`resume_pending_calls`] +
//! [`replay_unit_into_session`]) and finishes the unit from the
//! turn report ([`finish_turn_unit`]).

use hatch_agent::config::TurnContinuation;
use hatch_agent::{SessionStore, StepEvent};
use hatch_browser::Broker;
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_core::{CancelToken, Error, Result, Trust};
use hatch_llm::{ChatMessage, Role, ToolCall};
use hatch_policy::{ApprovalQueue, Gatekeeper, PolicyConfig};
use hatch_store::{params, Db, DbResultExt};
use hatch_tasks::{
    ExecStatus, ExecUnit, Lease, ResumePosition, TaskApprovals, TaskStore, UnitCallSpec,
    UnitContext, UnitStore,
};
use hatch_tools::{
    dispatch_call, BrowserClickExecutor, BrowserOpenExecutor, ExecutorRegistry, FetchUrlExecutor,
    IntentJudge, IntentReview, ToolContext,
};
use std::cell::Cell;
use std::sync::Arc;

/// The executors a ReAct turn dispatches through: `web_fetch` always,
/// plus the browser open/click executors whenever the turn has a
/// broker. One constructor shared by the normal path and the resume
/// path, so they can never drift apart again — the resume path used
/// to build an empty registry, and a pending browser call died as
/// "no executor" instead of running.
pub(crate) fn react_executors(broker: Option<Arc<Broker>>) -> ExecutorRegistry {
    let mut exec = ExecutorRegistry::new().with(Arc::new(FetchUrlExecutor {
        limits: hatch_tools::web::FetchLimits::default(),
    }));
    if let Some(b) = broker {
        exec = exec
            .with(Arc::new(BrowserOpenExecutor { broker: b.clone() }))
            .with(Arc::new(BrowserClickExecutor { broker: b }));
    }
    exec
}

/// Stops a turn whose decision batch could not be recorded, and keeps
/// why. The turn itself only sees a cancellation.
#[derive(Default)]
pub(crate) struct Halt {
    pub cancel: CancelToken,
    error: Cell<Option<Error>>,
}

impl Halt {
    fn stop(&self, error: Error) {
        self.error.set(Some(error));
        self.cancel.cancel("任务的执行记录没有写入，已停止本回合");
    }

    /// The recording error, if that is what ended the turn.
    pub(crate) fn check(&self) -> Result<()> {
        self.error.take().map_or(Ok(()), Err)
    }
}

pub(crate) struct TaskTurnState {
    pub session: String,
    pub origin: String,
    pub resume: Option<ResumePosition>,
    pub continuation: Option<TurnContinuation>,
}

pub(crate) fn task_turn_state(db: &Db, task_id: &str, now: &Timestamp) -> Result<TaskTurnState> {
    let units = UnitStore::new(db);
    let sessions = SessionStore::new(db);
    let resume = units
        .resume_position(task_id)?
        .filter(|pos| pos.step_id == "gather");
    let unit = match resume.as_ref().and_then(|pos| pos.unit_seq) {
        Some(seq) => units.get_unit(task_id, seq)?,
        None => None,
    };
    let recorded_origin = unit
        .as_ref()
        .map(|u| u.origin.as_str())
        .filter(|o| !o.is_empty());
    let title = format!("task:{task_id}");
    let session = match recorded_origin.and_then(|o| o.strip_prefix("chat:")) {
        Some(id) if sessions.exists(id)? => id.to_string(),
        _ => {
            // Legacy units have no origin. Look up the task's exact
            // session title without the recent-session list limit.
            let at = match unit.as_ref() {
                Some(u) => parse_rfc3339(&u.created_at)?,
                None => *now,
            };
            let session = match sessions.latest_with_title(&title, &at)? {
                Some(id) => id,
                None => sessions.create(&title, now)?,
            };
            hatch_store::lineage::record(&db.conn(), &format!("chat:{session}"), &title, now)?;
            session
        }
    };
    let origin = recorded_origin.map_or_else(|| format!("chat:{session}"), str::to_string);
    let continuation = match unit.filter(|u| !u.turn_id.is_empty()) {
        Some(unit) => {
            // A later recovery may follow a batch written by an earlier
            // recovery. Use the original start for clarification lookup.
            let started_at: String = db
                .conn()
                .query_row(
                    "SELECT MIN(created_at) FROM task_units WHERE task_id = ?1 AND turn_id = ?2",
                    params![task_id, unit.turn_id],
                    |row| row.get(0),
                )
                .db()?;
            Some(TurnContinuation {
                turn_id: unit.turn_id,
                next_step: usize::try_from(unit.batch_step).map_or(0, |step| step + 1),
                started_at: parse_rfc3339(&started_at)?,
            })
        }
        None => None,
    };
    Ok(TaskTurnState {
        session,
        origin,
        resume,
        continuation,
    })
}

/// Record one hook event into the unit store. On `Decision`, begin a
/// unit with the recorded batch — or reuse the step's latest unit
/// when it is the SAME batch re-decided (same turn, same in-turn
/// step, same call ids), e.g. after clarifications arrived. The
/// batch identity is the turn plus the step: call ids alone cannot
/// identify a batch, because a provider that synthesises ids per
/// response (Gemini's `gemini_call_0`) reuses the same id on every
/// step. A different batch never reuses, even with identical ids.
/// The batch also records the `origin` the turn dispatches with, so
/// a resumed worker re-dispatches under the same origin: the
/// question idempotency key, the clarification reader and the
/// browser owner check all key on origin, and the resume path's old
/// `task:<unit_seq>` invention would re-ask an answered question
/// and refuse the turn's browser session.
/// On `Result`, record the observation. On `Answer`, remember the
/// text (the unit is finished by the caller, which owns the turn's
/// counts). A new batch that cannot be recorded (the lease is lost, the
/// database refuses) stops the turn through `halt` before any of its
/// calls is dispatched: nobody could resume it, and an approval it asked
/// for would not belong to the task.
/// `simulated` is set when the offline script decides: it counts the calls
/// put down with their batches, which the end of the turn must not add again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_turn_event(
    units: &UnitStore,
    task_id: &str,
    step_id: &str,
    lease: &Lease,
    current_unit: &Cell<Option<i64>>,
    answer: &Cell<Option<String>>,
    simulated: Option<&Cell<u64>>,
    ev: StepEvent,
    origin: &str,
    now: &Timestamp,
    kill_after_decision: bool,
    halt: &Halt,
) {
    match ev {
        StepEvent::Decision {
            step,
            calls,
            turn_id,
            intent_digest,
            intent_text,
            tainted,
            ..
        } => {
            let specs: Vec<UnitCallSpec> = calls
                .into_iter()
                .map(|c| UnitCallSpec {
                    id: c.id,
                    tool: c.name,
                    arguments: c.arguments,
                })
                .collect();
            let ids: Vec<&str> = specs.iter().map(|c| c.id.as_str()).collect();
            // Reuse only for the same batch: same turn, same
            // in-turn step, same call ids. A new step with the
            // same ids is a new batch (a provider that
            // synthesises ids per response reuses them across
            // steps); reusing it would overwrite the old batch's
            // intent while keeping its calls, so resume would
            // re-dispatch the wrong action and drop the new
            // batch's results as duplicates. Pre-fix units carry
            // batch_step -1 and never match a real step.
            let reuse = units
                .latest_unit(task_id, step_id)
                .ok()
                .flatten()
                .and_then(|u| {
                    let same: Vec<&str> = u.calls.iter().map(|c| c.id.as_str()).collect();
                    if !turn_id.is_empty()
                        && u.turn_id == turn_id
                        && u.batch_step == step as i64
                        && same == ids
                    {
                        Some(u.unit_seq)
                    } else {
                        None
                    }
                });
            match reuse {
                Some(seq) => {
                    current_unit.set(Some(seq));
                    // Same batch, possibly a newer intent: the turn
                    // may have gained clarifications since the first
                    // decision, so the stored text and digest move
                    // with the latest decision.
                    let _ = units.update_intent(
                        task_id,
                        lease,
                        seq,
                        &intent_text,
                        &intent_digest,
                        now,
                    );
                }
                None => {
                    let ctx = UnitContext {
                        turn_id,
                        intent_digest,
                        intent_text,
                        batch_taint: tainted,
                        batch_step: step as i64,
                        origin: origin.to_string(),
                        simulated: simulated.is_some(),
                    };
                    match units.begin_unit(task_id, lease, step_id, &specs, &ctx, now) {
                        Ok(unit) => {
                            current_unit.set(Some(unit.unit_seq));
                            if let Some(noted) = simulated {
                                noted.set(noted.get() + 1);
                            }
                            if kill_after_decision {
                                panic!("drill: terminate after decision");
                            }
                        }
                        Err(e) => halt.stop(e),
                    }
                }
            }
        }
        StepEvent::Result {
            call_id,
            tool,
            content,
            trust,
            ..
        } => {
            if let Some(seq) = current_unit.get() {
                let _ = units.record_result(
                    task_id,
                    lease,
                    seq,
                    &call_id,
                    &tool,
                    &content,
                    trust.as_str(),
                    now,
                );
            }
        }
        StepEvent::Answer { text, .. } => {
            answer.set(Some(text));
        }
    }
}

/// Re-dispatch the pending calls of a recorded unit directly (no
/// model call): the batch is already durable, only the observations
/// are missing. The calls run through the turn's own registry — a
/// web_fetch pending from a killed ReAct turn must re-dispatch
/// through web_fetch, not fail as an unknown tool. `broker` rebuilds
/// the turn's executors (see [`react_executors`]): the resume path
/// gets exactly the executors the normal path had, including the
/// browser executors when the original turn had a broker. Returns
/// the number of calls re-dispatched.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resume_pending_calls(
    db: &Db,
    task_id: &str,
    tools: &hatch_tools::Registry,
    pending: &[UnitCallSpec],
    lease: &Lease,
    unit_seq: i64,
    now: &Timestamp,
    tz: &chrono_tz::Tz,
    user_email: &str,
    user_name: &str,
    judge: Option<&dyn IntentJudge>,
    intent: &str,
    mode: hatch_tools::IntentGateMode,
    broker: Option<Arc<Broker>>,
    session_origin: &str,
) -> Result<usize> {
    let units = UnitStore::new(db);
    let exec = react_executors(broker);
    let gate = Gatekeeper::new(PolicyConfig::default());
    let cancel = CancelToken::new();
    // Rebuild the original decision's trust state: the batch-start
    // taint persisted with the unit, merged in call order with the
    // recorded results. Deriving taint from results alone loses it
    // when the worker died after the batch but before any result.
    let unit = units.get_unit(task_id, unit_seq)?;
    let context_missing = unit.as_ref().map(|u| u.turn_id.is_empty()).unwrap_or(true);
    let turn_id = unit
        .as_ref()
        .map(|u| u.turn_id.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("task:{task_id}:{unit_seq}"));
    // Restore the intent the turn decided with: the recorded
    // composed text (user message plus `ask_user` clarifications),
    // checked against its recorded digest. A mismatch means the
    // stored record is corrupt or from another intent — refuse
    // rather than silently judging against the raw prompt, which
    // could allow what the user never authorised. Units recorded
    // before the text was stored carry none and keep judging
    // against the raw prompt, as before.
    let recorded_text = unit.as_ref().map(|u| u.intent_text.clone()).unwrap_or_default();
    let recorded_digest = unit.as_ref().map(|u| u.intent_digest.clone()).unwrap_or_default();
    let intent = if recorded_text.is_empty() {
        intent.to_string()
    } else {
        let digest = hatch_tools::intent::intent_digest(&recorded_text);
        if !recorded_digest.is_empty() && digest != recorded_digest {
            return Err(Error::Invalid(format!(
                "recorded intent for unit {unit_seq} fails its digest check; refusing to judge the resumed batch"
            )));
        }
        recorded_text
    };
    let mut tainted = unit.as_ref().map(|u| u.batch_taint).unwrap_or(false)
        || units
            .unit_results(task_id, unit_seq)?
            .iter()
            .any(|r| r.trust == "untrusted");
    // Dispatch under the origin the turn recorded: the question
    // idempotency key, the clarification reader and the browser
    // owner check all key on origin, so resuming under a different
    // origin would re-ask an answered question and refuse the
    // turn's browser session. Legacy units use the task's chat origin.
    let origin = unit
        .as_ref()
        .map(|u| u.origin.clone())
        .filter(|o| !o.is_empty())
        .unwrap_or_else(|| session_origin.to_string());
    for spec in pending {
        let call = ToolCall {
            id: spec.id.clone(),
            name: spec.tool.clone(),
            arguments: spec.arguments.clone(),
        };
        let ctx = ToolContext {
            db,
            now: *now,
            tz: *tz,
            user_email: user_email.to_string(),
            user_name: user_name.to_string(),
            origin: origin.clone(),
            turn_id: turn_id.clone(),
            tainted,
            call_id: call.id.clone(),
            cancel: cancel.clone(),
            intent_review: judge.map(|j| IntentReview {
                judge: j,
                intent: intent.to_string(),
                turn_id: turn_id.clone(),
                context_missing,
                mode,
            }),
        };
        let (tool, content, trust, approvals) = if hatch_agent::bridge::is_meta_call(&call.name) {
            let (content, trust, approvals, tool, _) =
                hatch_agent::bridge_call::bridge_call(tools, &exec, &gate, &call, &None, &ctx);
            (tool, content, trust, approvals)
        } else {
            let out = dispatch_call(tools, &exec, &gate, &call, &ctx);
            (call.name, out.content, out.trust, out.approval_id.into_iter().collect())
        };
        // A batch recorded with its turn binds what it asks for by itself
        // (see `hatch_store`); one from before that names no turn.
        if context_missing {
            bind_own_approvals(db, task_id, &origin, &approvals, unit.as_ref(), now)?;
        }
        if trust.is_untrusted() {
            tainted = true;
        }
        let _ = units.record_result(
            task_id,
            lease,
            unit_seq,
            &call.id,
            &tool,
            &content,
            trust.as_str(),
            now,
        );
    }
    Ok(pending.len())
}

/// Bind the approvals a batch without a recorded turn asked for to its
/// task. One another conversation asked for is not the task's.
fn bind_own_approvals(
    db: &Db,
    task_id: &str,
    origin: &str,
    approvals: &[String],
    unit: Option<&ExecUnit>,
    now: &Timestamp,
) -> Result<()> {
    let queue = ApprovalQueue::new(db);
    for id in approvals {
        let approval = queue.get(id)?;
        if approval.origin != origin {
            continue;
        }
        let Some(task) = TaskStore::new(db).get(task_id)? else {
            continue;
        };
        let step = unit.map_or("", |u| u.step_id.as_str());
        TaskApprovals::new(db).link(task_id, id, task.plan_version, step, now)?;
    }
    Ok(())
}

/// Replay a recorded unit's batch + observations into the session, so
/// the resumed turn answers from history instead of re-deciding.
pub(crate) fn replay_unit_into_session(
    db: &Db,
    sessions: &SessionStore,
    session_id: &str,
    task_id: &str,
    step_id: &str,
    unit_seq: i64,
    now: &Timestamp,
) -> Result<()> {
    let units = UnitStore::new(db);
    let Some(unit) = units.latest_unit(task_id, step_id)? else {
        return Ok(());
    };
    if unit.unit_seq != unit_seq {
        return Ok(());
    }
    let results = units.unit_results(task_id, unit_seq)?;
    let calls: Vec<ToolCall> = unit
        .calls
        .iter()
        .map(|c| ToolCall {
            id: c.id.clone(),
            name: c.tool.clone(),
            arguments: c.arguments.clone(),
        })
        .collect();
    // The worker can stop after appending the assistant call or a tool
    // result but before recording the observation in the unit store.
    let (_, history) = sessions.active(session_id)?;
    let existing = history
        .iter()
        .rposition(|row| row.message.role != Role::Tool)
        .filter(|&index| history[index].message.tool_calls == calls)
        .map(|index| &history[index + 1..]);
    if existing.is_none() {
        sessions.append(
            session_id,
            &ChatMessage::assistant_tools("", calls),
            Trust::System,
            now,
        )?;
    }
    for spec in &unit.calls {
        if let Some(r) = results.iter().find(|r| r.call_id == spec.id) {
            if existing.is_some_and(|rows| {
                rows.iter()
                    .any(|row| row.message.tool_call_id.as_deref() == Some(r.call_id.as_str()))
            }) {
                continue;
            }
            sessions.append(
                session_id,
                &ChatMessage::tool(&r.call_id, &r.content),
                Trust::parse(&r.trust).unwrap_or(Trust::System),
                now,
            )?;
        }
    }
    Ok(())
}

/// Finish the turn's unit from the turn report: the unit's model
/// calls plus the report's, and the tool-call count as the larger of
/// the recorded batch and the report's. `simulated`: the offline script
/// answered the turn, not a model.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_turn_unit(
    db: &Db,
    task_id: &str,
    step_id: &str,
    lease: &Lease,
    unit_seq: i64,
    calls: u64,
    simulated: bool,
    tool_calls: u64,
    now: &Timestamp,
) -> Result<()> {
    let units = UnitStore::new(db);
    let (made, tc) = match units.latest_unit(task_id, step_id)? {
        Some(u) if u.unit_seq == unit_seq => {
            let before = if simulated { u.simulated_calls } else { u.model_calls };
            (before + calls, (u.calls.len() as u64).max(tool_calls))
        }
        _ => (calls, tool_calls),
    };
    let _ = finish_calls(&units, task_id, lease, unit_seq, made, simulated, tc, now);
    Ok(())
}

/// Finish a unit with the calls it made, put down as what they were.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_calls(
    units: &UnitStore,
    task_id: &str,
    lease: &Lease,
    unit_seq: i64,
    calls: u64,
    simulated: bool,
    tool_calls: u64,
    now: &Timestamp,
) -> Result<()> {
    let done = ExecStatus::Done;
    if simulated {
        units.finish_simulated_unit(task_id, lease, unit_seq, done, calls, tool_calls, now)
    } else {
        units.finish_unit(task_id, lease, unit_seq, done, calls, tool_calls, now)
    }
}

/// Whether a caught panic is the drill's kill point.
pub(crate) fn is_drill_panic(p: &Box<dyn std::any::Any + Send>) -> bool {
    p.downcast_ref::<&str>()
        .is_some_and(|s| s.contains("drill: terminate"))
        || p.downcast_ref::<String>()
            .is_some_and(|s| s.contains("drill: terminate"))
}

/// The error a drill kill point returns (so the worker dies exactly
/// where the drill asked it to).
pub(crate) fn drill_kill_error() -> Error {
    Error::Invalid("drill: worker terminated after decision".into())
}

#[cfg(test)]
#[path = "../../tests/unit/commands/task_turn.rs"]
mod tests;
