use super::*;
use hatch_tasks::{TaskStore, DEFAULT_LEASE_TTL_SECS};
use hatch_tools::intent::{IntentJudgeInput, IntentJudgement, IntentVerdict};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// The resumed batch calls propose_event (deferred WriteCalendar)
// through the default registry: under the resume path's default
// policy it queues, which is a dispatch L0 judges.

struct CaptureJudge {
    seen_tainted: Arc<Mutex<Vec<bool>>>,
    seen_intent: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
}

impl IntentJudge for CaptureJudge {
    fn judge(
        &self,
        input: &IntentJudgeInput,
        _cancel: &CancelToken,
    ) -> Result<IntentJudgement> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_tainted.lock().unwrap().push(input.tainted);
        self.seen_intent.lock().unwrap().push(input.intent.clone());
        Ok(IntentJudgement {
            verdict: IntentVerdict::Allow,
            reason: "stub".into(),
            failure: None,
        })
    }
    fn version(&self) -> &str {
        "stub-v1"
    }
}

fn capture_judge() -> CaptureJudge {
    CaptureJudge {
        seen_tainted: Arc::new(Mutex::new(Vec::new())),
        seen_intent: Arc::new(Mutex::new(Vec::new())),
        calls: Arc::new(AtomicUsize::new(0)),
    }
}

/// The composed intent a turn decided with: the raw prompt plus
/// the user's answer to the question asked in that turn.
fn composed_intent() -> String {
    let base = "把其中一个评审会改到周五";
    let clarifications = vec![hatch_tools::intent::IntentClarification {
        question_id: "apr_1".into(),
        question: "改到周五几点？".into(),
        answer: "15:00".into(),
    }];
    hatch_tools::intent::compose_intent(base, &clarifications)
}

fn setup(unit_ctx: &UnitContext) -> (Db, String, Lease, i64, Vec<UnitCallSpec>) {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let now = hatch_core::time::now();
    let task = store
        .create("worker", "简报", "daemon", "", 3, None, &now)
        .unwrap();
    let claimed = store
        .start(&task.id, "worker", DEFAULT_LEASE_TTL_SECS, &now)
        .unwrap();
    let lease = claimed.lease().unwrap();
    let specs = vec![UnitCallSpec {
        id: "c1".into(),
        tool: "propose_event".into(),
        arguments: json!({"title": "周会", "start": "2026-11-24 10:00"}),
    }];
    let unit = UnitStore::new(&db)
        .begin_unit(&task.id, &lease, "gather", &specs, unit_ctx, &now)
        .unwrap();
    (db, task.id, lease, unit.unit_seq, specs)
}

fn resume(
    db: &Db,
    task_id: &str,
    lease: &Lease,
    seq: i64,
    specs: &[UnitCallSpec],
    judge: &CaptureJudge,
) {
    resume_with_prompt(db, task_id, lease, seq, specs, judge, "建个周会").unwrap();
}

fn resume_with_prompt(
    db: &Db,
    task_id: &str,
    lease: &Lease,
    seq: i64,
    specs: &[UnitCallSpec],
    judge: &CaptureJudge,
    prompt: &str,
) -> Result<usize> {
    let tools = hatch_office::office_registry();
    let now = hatch_core::time::now();
    resume_pending_calls(
        db,
        task_id,
        &tools,
        specs,
        lease,
        seq,
        &now,
        &chrono_tz::Asia::Shanghai,
        "me@corp.com",
        "Me",
        Some(judge),
        prompt,
        hatch_tools::IntentGateMode::Observe,
        None,
        "chat:fallback",
    )
}

fn verdict_rows(db: &Db) -> Vec<(String, i64, i64, i64)> {
    let conn = db.conn();
    let mut st = conn
        .prepare("SELECT turn_id, tainted, cache_hit, context_missing FROM intent_verdicts ORDER BY id")
        .unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<hatch_store::rusqlite::Result<Vec<_>>>()
        .unwrap()
}

/// The v2.1 crash case: untrusted content was read earlier in
/// the turn, the decision batch was persisted, and the worker
/// died before any call of the batch ran. Resume must keep the
/// original taint — deriving it from recorded results alone
/// would read `tainted=false` here.
#[test]
fn resume_keeps_batch_start_taint_without_results() {
    let ctx = UnitContext {
        turn_id: "turn-1".into(),
        intent_digest: "d".into(),
        intent_text: String::new(),
        batch_taint: true,
        batch_step: 0,
        origin: "chat:sess-1".into(),
        simulated: false,
    };
    let (db, task_id, lease, seq, specs) = setup(&ctx);
    let judge = capture_judge();
    resume(&db, &task_id, &lease, seq, &specs, &judge);
    assert_eq!(*judge.seen_tainted.lock().unwrap(), vec![true]);
    let rows = verdict_rows(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "turn-1");
    assert_eq!(rows[0].1, 1, "recorded tainted");
    assert_eq!(rows[0].3, 0, "context present");
    // Second replay with the queued approval removed (as if the
    // first process died between judging and submitting): the
    // verdict is reused from the per-turn cache.
    db.conn().execute("DELETE FROM approvals", []).unwrap();
    resume(&db, &task_id, &lease, seq, &specs, &judge);
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);
    let rows = verdict_rows(&db);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].2, 1, "cache_hit");
}

/// Pre-v24 units carry no turn context: marked missing, and
/// verdicts are never reused for them.
#[test]
fn resume_without_context_never_reuses_verdict() {
    let (db, task_id, lease, seq, specs) = setup(&UnitContext::default());
    let judge = capture_judge();
    resume(&db, &task_id, &lease, seq, &specs, &judge);
    db.conn().execute("DELETE FROM approvals", []).unwrap();
    resume(&db, &task_id, &lease, seq, &specs, &judge);
    assert_eq!(
        judge.calls.load(Ordering::SeqCst),
        2,
        "no reuse without context"
    );
    let rows = verdict_rows(&db);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.3 == 1), "context_missing: {rows:?}");
    assert!(rows.iter().all(|r| r.2 == 0), "no cache hits: {rows:?}");
}

/// RED (review round 2, P2): the user answered, then the worker
/// died after the decision was recorded and before any call ran.
/// Resume must judge the batch against the recorded composed
/// intent — prompt plus the answer — not the raw prompt the
/// caller passes as a fallback.
#[test]
fn resume_uses_recorded_intent_with_clarifications() {
    let composed = composed_intent();
    let ctx = UnitContext {
        turn_id: "turn-1".into(),
        intent_digest: hatch_tools::intent::intent_digest(&composed),
        intent_text: composed.clone(),
        batch_taint: false,
        batch_step: 0,
        origin: "chat:sess-1".into(),
        simulated: false,
    };
    let (db, task_id, lease, seq, specs) = setup(&ctx);
    let judge = capture_judge();
    resume(&db, &task_id, &lease, seq, &specs, &judge);
    assert_eq!(*judge.seen_intent.lock().unwrap(), vec![composed]);
}

/// A recorded intent whose digest does not match is refused, not
/// silently replaced by the raw prompt: a mismatch means the
/// stored record is corrupt or from another intent, and judging
/// the resumed batch against the bare prompt could allow what
/// the user never authorised.
#[test]
fn resume_refuses_intent_digest_mismatch() {
    let composed = composed_intent();
    let ctx = UnitContext {
        turn_id: "turn-1".into(),
        intent_digest: "bogus".into(),
        intent_text: composed,
        batch_taint: false,
        batch_step: 0,
        origin: "chat:sess-1".into(),
        simulated: false,
    };
    let (db, task_id, lease, seq, specs) = setup(&ctx);
    let judge = capture_judge();
    let err = resume_with_prompt(&db, &task_id, &lease, seq, &specs, &judge, "建个周会")
        .expect_err("digest mismatch must refuse the resume");
    assert!(err.to_string().contains("digest"), "{err}");
    assert_eq!(judge.calls.load(Ordering::SeqCst), 0, "nothing judged");
}

/// Pre-fix units carry no recorded intent: resume keeps judging
/// against the raw prompt, as before.
#[test]
fn resume_without_recorded_intent_uses_raw_prompt() {
    let (db, task_id, lease, seq, specs) = setup(&UnitContext::default());
    let judge = capture_judge();
    resume(&db, &task_id, &lease, seq, &specs, &judge);
    assert_eq!(
        *judge.seen_intent.lock().unwrap(),
        vec!["建个周会".to_string()]
    );
}

/// The shared constructor: fetch always, browser executors only
/// with a broker — the same registry the normal path runs with.
/// Broker construction launches nothing, so this needs no
/// Chromium.
#[test]
fn react_executors_register_fetch_and_browser_with_broker() {
    let without = react_executors(None);
    assert!(without.get("fetch_url").is_some());
    assert!(without.get("browser_open").is_none());
    assert!(without.get("browser_click").is_none());

    let dir = tempfile::tempdir().unwrap();
    let broker = Arc::new(hatch_browser::Broker::new(
        hatch_browser::BrowserConfig::new(dir.path()),
    ));
    let with = react_executors(Some(broker));
    assert!(with.get("fetch_url").is_some());
    assert!(with.get("browser_open").is_some());
    assert!(with.get("browser_click").is_some());
}

/// A browser call recorded before a crash must actually run on
/// resume — through the browser executors, not die as
/// "no executor". Skipped without Chromium, like the other
/// browser tests.
#[test]
fn resume_redispatches_a_pending_browser_call() {
    use hatch_browser::testkit::MockSite;
    use hatch_browser::{find_chromium, Broker, BrowserConfig};
    if find_chromium(None).is_none() {
        eprintln!("SKIP: no Chromium found (set HATCH_CHROMIUM to run the browser tests)");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = BrowserConfig::new(dir.path());
    cfg.allow_loopback = true;
    cfg.ca_bundle = None;
    let broker = Arc::new(Broker::new(cfg));
    let site = MockSite::start().unwrap();

    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let now = hatch_core::time::now();
    let task = store
        .create("worker", "调研", "daemon", "", 3, None, &now)
        .unwrap();
    let claimed = store
        .start(&task.id, "worker", DEFAULT_LEASE_TTL_SECS, &now)
        .unwrap();
    let lease = claimed.lease().unwrap();
    let specs = vec![UnitCallSpec {
        id: "c-web".into(),
        tool: "browser_open".into(),
        arguments: json!({"url": site.url("/article")}),
    }];
    let unit = UnitStore::new(&db)
        .begin_unit(
            &task.id,
            &lease,
            "gather",
            &specs,
            &UnitContext {
                turn_id: "turn-1".into(),
                intent_digest: "d".into(),
                intent_text: String::new(),
                batch_taint: false,
                batch_step: 0,
                origin: "chat:sess-1".into(),
                simulated: false,
            },
            &now,
        )
        .unwrap();
    // The normal path's registry: default + web_fetch + browser
    // tools backed by the same broker.
    let tools = super::super::task_react_turn::react_tools(hatch_office::office_registry(), Some(broker.clone()));
    resume_pending_calls(
        &db,
        &task.id,
        &tools,
        &specs,
        &lease,
        unit.unit_seq,
        &now,
        &chrono_tz::Asia::Shanghai,
        "me@corp.com",
        "Me",
        None,
        "打开文章看看",
        hatch_tools::IntentGateMode::Off,
        Some(broker.clone()),
        "chat:fallback",
    )
    .unwrap();
    let results = UnitStore::new(&db)
        .unit_results(&task.id, unit.unit_seq)
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(
        results[0].content.contains("青鸟"),
        "resumed browser_open must return the page, not an executor error: {}",
        results[0].content
    );
}

/// A task + lease with no unit yet, for driving
/// `record_turn_event` directly.
fn setup_task() -> (Db, String, Lease) {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let now = hatch_core::time::now();
    let task = store
        .create("worker", "简报", "daemon", "", 3, None, &now)
        .unwrap();
    let claimed = store
        .start(&task.id, "worker", DEFAULT_LEASE_TTL_SECS, &now)
        .unwrap();
    (db, task.id, claimed.lease().unwrap())
}

fn decision_event(step: usize, turn_id: &str, intent_text: &str, calls: Vec<ToolCall>) -> StepEvent {
    StepEvent::Decision {
        step,
        calls,
        turn_id: turn_id.into(),
        intent_digest: hatch_tools::intent::intent_digest(intent_text),
        intent_text: intent_text.into(),
        tainted: false,
    }
}

/// Drive one hook event through `record_turn_event` with the
/// same `current_unit` cell across calls, as the real turn hook
/// does — so a `Result` lands on the unit its `Decision` began.
#[allow(clippy::too_many_arguments)]
fn record_event(
    db: &Db,
    task_id: &str,
    lease: &Lease,
    current_unit: &Cell<Option<i64>>,
    answer: &Cell<Option<String>>,
    ev: StepEvent,
    now: &hatch_core::time::Timestamp,
    origin: &str,
) {
    record_turn_event(
        &UnitStore::new(db),
        task_id,
        "gather",
        lease,
        current_unit,
        answer,
        None,
        ev,
        origin,
        now,
        false,
        &Halt::default(),
    );
}

fn ask_call() -> ToolCall {
    ToolCall {
        id: "gemini_call_0".into(),
        name: "ask_user".into(),
        arguments: json!({"question": "改到周五几点？", "options": [{"label": "15:00"}]}),
    }
}

fn propose_call() -> ToolCall {
    ToolCall {
        id: "gemini_call_0".into(),
        name: "propose_event".into(),
        arguments: json!({"title": "评审会", "start": "2026-11-27 15:00"}),
    }
}

/// RED (review round 3, P1): two consecutive steps whose first
/// call shares the model call id (Gemini synthesises
/// `gemini_call_0` per response when the response carries no
/// native id) must NOT reuse one unit. The second decision is
/// a new batch even though the id list is identical — reusing
/// would leave the question batch in `calls_json` while the
/// intent was already overwritten with the calendar step's.
#[test]
fn same_call_id_across_steps_starts_a_new_unit() {
    let (db, task_id, lease) = setup_task();
    let now = hatch_core::time::now();
    let current = Cell::new(None);
    let answer = Cell::new(None);
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(0, "turn-1", "把其中一个评审会改到周五", vec![ask_call()]),
        &now,
        "chat:sess-1",
    );
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(1, "turn-1", &composed_intent(), vec![propose_call()]),
        &now,
        "chat:sess-1",
    );
    let units = UnitStore::new(&db);
    let first = units.get_unit(&task_id, 1).unwrap().expect("step-0 unit");
    assert_eq!(
        first.calls[0].tool, "ask_user",
        "step 0 keeps its question batch"
    );
    let second = units
        .get_unit(&task_id, 2)
        .unwrap()
        .expect("step 1 must be a new batch, not a reuse of the question unit");
    assert_eq!(
        second.calls[0].tool, "propose_event",
        "step 1 must record the calendar batch: {second:?}"
    );
    assert_eq!(second.calls[0].id, "gemini_call_0");
}

/// Same batch re-decided (same turn, same step, same call ids)
/// still reuses the unit and refreshes the stored intent: a
/// turn that gains clarifications re-decides the same batch
/// instead of starting a new one.
#[test]
fn same_batch_redecision_reuses_unit_and_refreshes_intent() {
    let (db, task_id, lease) = setup_task();
    let now = hatch_core::time::now();
    let current = Cell::new(None);
    let answer = Cell::new(None);
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(0, "turn-1", "把其中一个评审会改到周五", vec![ask_call()]),
        &now,
        "chat:sess-1",
    );
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(0, "turn-1", &composed_intent(), vec![ask_call()]),
        &now,
        "chat:sess-1",
    );
    let units = UnitStore::new(&db);
    let latest = units.latest_unit(&task_id, "gather").unwrap().unwrap();
    assert_eq!(latest.unit_seq, 1, "same batch reuses its unit");
    assert_eq!(
        latest.intent_text,
        composed_intent(),
        "stored intent moves with the latest decision"
    );
    assert!(
        units.get_unit(&task_id, 2).unwrap().is_none(),
        "no second unit for a re-decision"
    );
}

/// The hook records the turn's origin with the batch, so resume
/// can dispatch under it. A re-decision of the same batch keeps
/// the origin (reuse only refreshes the intent).
#[test]
fn record_turn_event_persists_origin() {
    let (db, task_id, lease) = setup_task();
    let now = hatch_core::time::now();
    let current = Cell::new(None);
    let answer = Cell::new(None);
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(0, "turn-1", "把其中一个评审会改到周五", vec![ask_call()]),
        &now,
        "chat:sess-1",
    );
    let unit = UnitStore::new(&db)
        .get_unit(&task_id, 1)
        .unwrap()
        .expect("unit recorded");
    assert_eq!(unit.origin, "chat:sess-1");
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(0, "turn-1", &composed_intent(), vec![ask_call()]),
        &now,
        "chat:sess-1",
    );
    let unit = UnitStore::new(&db)
        .get_unit(&task_id, 1)
        .unwrap()
        .expect("unit kept");
    assert_eq!(unit.origin, "chat:sess-1");
}

/// RED (review round 3, P1 — the user-specified core path):
/// `ask_user` answered, the next step proposes the calendar
/// action with the SAME model call id, and the worker dies
/// before dispatch. Resume must re-dispatch the calendar
/// action (not the question), and L0 must judge it against
/// this turn's answer.
#[test]
fn resume_after_ask_user_answer_dispatches_calendar_action() {
    let (db, task_id, lease) = setup_task();
    let now = hatch_core::time::now();
    let current = Cell::new(None);
    let answer = Cell::new(None);
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(0, "turn-1", "把其中一个评审会改到周五", vec![ask_call()]),
        &now,
        "chat:sess-1",
    );
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        StepEvent::Result {
            step: 0,
            facts: None,
            call_id: "gemini_call_0".into(),
            tool: "ask_user".into(),
            content: "{\"answered\": true, \"choice\": \"15:00\"}".into(),
            trust: Trust::System,
        },
        &now,
        "chat:sess-1",
    );
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(1, "turn-1", &composed_intent(), vec![propose_call()]),
        &now,
        "chat:sess-1",
    );
    // Crash before dispatch: nothing ran for the step-1 unit yet.
    let units = UnitStore::new(&db);
    let unit2 = units
        .get_unit(&task_id, 2)
        .unwrap()
        .expect("step-1 unit must exist as its own batch");
    assert_eq!(unit2.calls[0].tool, "propose_event");
    assert!(
        units.unit_results(&task_id, 2).unwrap().is_empty(),
        "nothing dispatched before the crash"
    );
    let judge = capture_judge();
    let specs = unit2.calls.clone();
    resume_pending_calls(
        &db,
        &task_id,
        &hatch_office::office_registry(),
        &specs,
        &lease,
        2,
        &now,
        &chrono_tz::Asia::Shanghai,
        "me@corp.com",
        "Me",
        Some(&judge),
        "把其中一个评审会改到周五",
        hatch_tools::IntentGateMode::Observe,
        None,
        "chat:fallback",
    )
    .unwrap();
    assert_eq!(
        *judge.seen_intent.lock().unwrap(),
        vec![composed_intent()],
        "L0 judges the resumed batch against this turn's answer"
    );
    let results = units.unit_results(&task_id, 2).unwrap();
    assert_eq!(results.len(), 1, "the resumed batch records its own result");
    assert_eq!(
        results[0].tool, "propose_event",
        "resumed batch dispatches the calendar action, not the question"
    );
    assert_eq!(results[0].call_id, "gemini_call_0");
    let first_results = units.unit_results(&task_id, 1).unwrap();
    assert_eq!(first_results.len(), 1, "the question unit keeps its own result");
    assert_eq!(first_results[0].tool, "ask_user");
}

/// Ask the user a question in a thread (the real tool call,
/// which blocks until answered) and answer it from here, so the
/// test drives the exact idempotency key the tool derives.
/// Returns the tool's answer output.
fn ask_and_answer(
    db: &Db,
    origin: &str,
    turn_id: &str,
    call_id: &str,
    question: &str,
    options: &[&str],
    choice: usize,
) -> hatch_tools::ToolOutput {
    use hatch_tools::builtin::ask_user::{answer_question, AskUser, Choice};
    use hatch_tools::Tool;
    let args = json!({
        "question": question,
        "options": options,
        "timeout_secs": 30,
    });
    std::thread::scope(|s| {
        let handle = s.spawn(|| {
            let ctx = hatch_tools::ToolContext {
                db,
                now: hatch_core::time::now(),
                tz: "Asia/Shanghai".parse().unwrap(),
                user_email: "me@corp.com".into(),
                user_name: "Me".into(),
                origin: origin.into(),
                turn_id: turn_id.into(),
                tainted: false,
                call_id: call_id.into(),
                cancel: hatch_core::CancelToken::new(),
                intent_review: None,
            };
            AskUser.call(&args, &ctx).unwrap()
        });
        // Wait for the question row to appear, then answer it.
        let id = (0..500)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                hatch_policy::ApprovalQueue::new(db)
                    .list(None)
                    .ok()
                    .and_then(|rows| rows.into_iter().next().map(|r| r.id))
            })
            .expect("the question row never appeared");
        answer_question(
            db,
            &id,
            Some(Choice::Index(choice)),
            None,
            &hatch_core::time::now(),
        )
        .unwrap();
        handle.join().unwrap()
    })
}

/// RED (review round 4, P2): the user answered, then the worker
/// died after the tool call returned but before its Result event
/// was recorded. Resume re-dispatches the question: under the
/// recorded origin it finds the answered row instead of
/// creating a second question under `task:<unit_seq>`.
#[test]
fn resume_reuses_recorded_origin_for_answered_question() {
    let (db, task_id, lease) = setup_task();
    let now = hatch_core::time::now();
    let origin = "chat:sess-1";
    let out = ask_and_answer(
        &db,
        origin,
        "turn-1",
        "gemini_call_0",
        "改到周五几点？",
        &["15:00", "16:00"],
        0,
    );
    let v: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["answered"], true);
    assert_eq!(v["label"], "15:00");
    // The decision batch is recorded, but the worker dies before
    // the Result event lands: the call has no recorded result.
    let specs = vec![UnitCallSpec {
        id: "gemini_call_0".into(),
        tool: "ask_user".into(),
        arguments: json!({"question": "改到周五几点？", "options": ["15:00", "16:00"], "timeout_secs": 1}),
    }];
    let unit = UnitStore::new(&db)
        .begin_unit(
            &task_id,
            &lease,
            "gather",
            &specs,
            &UnitContext {
                turn_id: "turn-1".into(),
                intent_digest: "d".into(),
                intent_text: String::new(),
                batch_taint: false,
                batch_step: 0,
                origin: origin.into(),
                simulated: false,
            },
            &now,
        )
        .unwrap();
    let units = UnitStore::new(&db);
    assert!(
        units.unit_results(&task_id, unit.unit_seq).unwrap().is_empty(),
        "nothing recorded before the crash"
    );
    resume_pending_calls(
        &db,
        &task_id,
        &hatch_office::office_registry(),
        &specs,
        &lease,
        unit.unit_seq,
        &now,
        &chrono_tz::Asia::Shanghai,
        "me@corp.com",
        "Me",
        None,
        "把其中一个评审会改到周五",
        hatch_tools::IntentGateMode::Off,
        None,
        "chat:fallback",
    )
    .unwrap();
    // Still exactly one question row: resume found the answered one.
    let rows = hatch_policy::ApprovalQueue::new(&db).list(None).unwrap();
    assert_eq!(
        rows.len(),
        1,
        "resume must not ask a second question: {rows:?}"
    );
    let results = units.unit_results(&task_id, unit.unit_seq).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool, "ask_user");
    assert!(
        results[0].content.contains("15:00"),
        "resumed ask returns the recorded answer: {}",
        results[0].content
    );
}

/// RED (review round 4, P2): a browser session opened under the
/// turn's origin must stay usable after a crash. Resume
/// re-dispatches the read under the recorded origin, so the
/// owner check passes; under the old `task:<unit_seq>` origin
/// it denies the session as belonging to another conversation.
/// Skipped without Chromium, like the other browser tests.
#[test]
fn resume_reuses_recorded_origin_for_browser_session() {
    use hatch_browser::testkit::MockSite;
    use hatch_browser::{find_chromium, Broker, BrowserConfig};
    if find_chromium(None).is_none() {
        eprintln!("SKIP: no Chromium found (set HATCH_CHROMIUM to run the browser tests)");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = BrowserConfig::new(dir.path());
    cfg.allow_loopback = true;
    cfg.ca_bundle = None;
    let broker = Arc::new(Broker::new(cfg));
    let site = MockSite::start().unwrap();
    let (db, task_id, lease) = setup_task();
    let now = hatch_core::time::now();
    let origin = "chat:sess-1";
    // Open the page under the turn's origin, through the same
    // dispatch path the normal turn uses.
    let tools = super::super::task_react_turn::react_tools(hatch_office::office_registry(), Some(broker.clone()));
    let exec = react_executors(Some(broker.clone()));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let ctx = hatch_tools::ToolContext {
        db: &db,
        now,
        tz: chrono_tz::Asia::Shanghai,
        user_email: "me@corp.com".into(),
        user_name: "Me".into(),
        origin: origin.into(),
        turn_id: "turn-1".into(),
        tainted: false,
        call_id: "c-web".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    };
    let opened = hatch_tools::dispatch_call(
        &tools,
        &exec,
        &gate,
        &ToolCall {
            id: "c-web".into(),
            name: "browser_open".into(),
            arguments: json!({"url": site.url("/article")}),
        },
        &ctx,
    );
    assert!(
        opened.content.contains("青鸟"),
        "setup open must return the page: {}",
        opened.content
    );
    let sessions = hatch_browser::SessionStore::new(&db).list(false).unwrap();
    assert_eq!(sessions.len(), 1, "one session opened: {sessions:?}");
    assert_eq!(sessions[0].origin, origin);
    let session_id = sessions[0].id.clone();
    // Crash before the read ran: the unit holds a pending
    // browser_read for the opened session, no results yet.
    let specs = vec![UnitCallSpec {
        id: "c-read".into(),
        tool: "browser_read".into(),
        arguments: json!({"session": session_id}),
    }];
    let unit = UnitStore::new(&db)
        .begin_unit(
            &task_id,
            &lease,
            "gather",
            &specs,
            &UnitContext {
                turn_id: "turn-1".into(),
                intent_digest: "d".into(),
                intent_text: String::new(),
                batch_taint: false,
                batch_step: 0,
                origin: origin.into(),
                simulated: false,
            },
            &now,
        )
        .unwrap();
    resume_pending_calls(
        &db,
        &task_id,
        &tools,
        &specs,
        &lease,
        unit.unit_seq,
        &now,
        &chrono_tz::Asia::Shanghai,
        "me@corp.com",
        "Me",
        None,
        "打开文章看看",
        hatch_tools::IntentGateMode::Off,
        Some(broker.clone()),
        "chat:fallback",
    )
    .unwrap();
    let results = UnitStore::new(&db)
        .unit_results(&task_id, unit.unit_seq)
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(
        results[0].content.contains("青鸟"),
        "resumed read must return the page under the recorded origin: {}",
        results[0].content
    );
}

#[test]
fn legacy_question_survives_upgrade_and_reaches_the_next_steps_judge() {
    use hatch_agent::{Agent, AgentConfig, RunOptions};
    use hatch_llm::scripted::FnModel;
    use hatch_llm::{ChatResponse, Router};
    use hatch_policy::{ApprovalQueue, NewApproval, SubmitOutcome};
    use hatch_tools::builtin::ask_user::{answer_question, Choice, ASK_KIND};

    let (db, task_id, lease) = setup_task();
    let started = hatch_core::time::now();
    let resumed_at = started + chrono::Duration::seconds(30);
    let units = UnitStore::new(&db);
    units
        .ensure_steps(
            &task_id,
            &lease,
            &[hatch_tasks::StepSpec {
                step_id: "gather".into(),
                title: "Gather".into(),
                tool: "agent.turn".into(),
                arguments: json!({}),
                expected: String::new(),
            }],
            &started,
        )
        .unwrap();
    let sessions = SessionStore::new(&db);
    let title = format!("task:{task_id}");
    let session = sessions.create(&title, &started).unwrap();
    // A different session with the same title was created after the batch.
    sessions.create(&title, &resumed_at).unwrap();
    let origin = format!("chat:{session}");
    let turn_id = "turn-1";
    let prompt = "把评审会改到周五";
    let question = "改到周五几点？";
    let ask = ToolCall {
        id: "gemini_call_0".into(),
        name: "use_tool".into(),
        arguments: json!({"name": "ask_user", "arguments": {
            "question": question, "options": ["15:00", "16:00"], "timeout_secs": 1
        }}),
    };
    let current = Cell::new(None);
    let answer = Cell::new(None);
    record_event(
        &db,
        &task_id,
        &lease,
        &current,
        &answer,
        decision_event(0, turn_id, prompt, vec![ask.clone()]),
        &started,
        "",
    );
    // The original worker wrote the assistant call before it waited.
    sessions
        .append(&session, &ChatMessage::user(prompt), Trust::User, &started)
        .unwrap();
    sessions
        .append(
            &session,
            &ChatMessage::assistant_tools("", vec![ask.clone()]),
            Trust::System,
            &started,
        )
        .unwrap();

    let queue = ApprovalQueue::new(&db);
    let legacy = hatch_core::ids::stable_id("ask", &[&origin, &ask.id, question, turn_id]);
    let SubmitOutcome::Created(id) = queue.submit(&NewApproval {
        idempotency_key: legacy,
        kind: ASK_KIND.into(),
        class: hatch_policy::ActionClass::ReadPersonal,
        title: question.into(),
        preview: question.into(),
        payload: json!({"question": question, "options": [{"label": "15:00"}, {"label": "16:00"}], "allow_other": true}),
        reasons: vec![],
        origin: origin.clone(),
        turn_id: turn_id.into(),
        ttl: chrono::Duration::minutes(5),
    }, &started).unwrap() else {
        panic!("expected a legacy question");
    };
    answer_question(&db, &id, Some(Choice::Index(0)), None, &started).unwrap();

    let state = task_turn_state(&db, &task_id, &resumed_at).unwrap();
    assert_eq!(state.session, session);
    assert_eq!(state.origin, origin);
    let pos = state.resume.as_ref().unwrap();
    let seq = pos.unit_seq.unwrap();
    let tools = hatch_office::office_registry();
    resume_pending_calls(
        &db,
        &task_id,
        &tools,
        &pos.pending_calls,
        &lease,
        seq,
        &resumed_at,
        &chrono_tz::Asia::Shanghai,
        "me@corp.com",
        "Me",
        None,
        prompt,
        hatch_tools::IntentGateMode::Off,
        None,
        &state.origin,
    )
    .unwrap();
    assert_eq!(queue.list(None).unwrap().len(), 1);
    let results = units.unit_results(&task_id, seq).unwrap();
    assert_eq!(results[0].tool, "ask_user");

    // Replaying twice must produce one assistant call and one tool result.
    for _ in 0..2 {
        replay_unit_into_session(
            &db,
            &sessions,
            &session,
            &task_id,
            "gather",
            seq,
            &resumed_at,
        )
        .unwrap();
    }
    let history = sessions.active(&session).unwrap().1;
    assert_eq!(history.len(), 3);
    assert!(history[2].message.text_content().contains("15:00"));

    let judge_intents = Arc::new(Mutex::new(Vec::new()));
    let seen = judge_intents.clone();
    let mut propose = propose_call();
    let future =
        (resumed_at + chrono::Duration::days(3)).with_timezone(&chrono_tz::Asia::Shanghai);
    propose.arguments["start"] = json!(future.format("%Y-%m-%d %H:%M").to_string());
    let router = Router::single(Arc::new(FnModel::new("resume-script", move |req| {
        if req
            .messages
            .iter()
            .any(|m| m.text_content().contains("independent intent judge"))
        {
            let intent = req
                .messages
                .iter()
                .filter_map(|m| {
                    serde_json::from_str::<serde_json::Value>(&m.text_content()).ok()
                })
                .find_map(|v| v["intent"].as_str().map(str::to_string))
                .expect("judge request carries an intent");
            seen.lock().unwrap().push(intent);
            return Ok(ChatResponse::text(
                r#"{"verdict":"allow","reason":"scripted","cited_intent":"","cited_field":""}"#,
            ));
        }
        if req
            .messages
            .iter()
            .any(|m| m.tool_calls.iter().any(|c| c.name == "propose_event"))
        {
            Ok(ChatResponse::text("已按回答提交审批。"))
        } else {
            Ok(ChatResponse::calls(vec![propose.clone()]))
        }
    })));
    let agent = Agent {
        db: &db,
        router: &router,
        tools: &tools,
        executors: &ExecutorRegistry::new(),
        gate: &Gatekeeper::new(PolicyConfig::default()),
        config: AgentConfig {
            tz: chrono_tz::Asia::Shanghai,
            origin: Some(state.origin.clone()),
            intent_gate: hatch_tools::IntentGateMode::Observe,
            ..Default::default()
        },
    };
    agent
        .run_with_continuation(
            &session,
            prompt,
            &resumed_at,
            RunOptions {
                on_step_event: Some(&mut |ev| {
                    record_event(
                        &db,
                        &task_id,
                        &lease,
                        &current,
                        &answer,
                        ev,
                        &resumed_at,
                        &state.origin,
                    );
                }),
                ..Default::default()
            },
            state.continuation.as_ref(),
        )
        .unwrap();

    let next = units
        .get_unit(&task_id, seq + 1)
        .unwrap()
        .expect("the new decision has its own batch");
    assert_eq!(next.turn_id, turn_id);
    assert_eq!(next.batch_step, 1);
    assert!(judge_intents
        .lock()
        .unwrap()
        .iter()
        .any(|intent| { intent.contains(question) && intent.contains("15:00") }));
    let again = task_turn_state(&db, &task_id, &resumed_at).unwrap();
    let continuation = again.continuation.unwrap();
    assert_eq!(continuation.next_step, 2);
    assert_eq!(continuation.started_at.timestamp(), started.timestamp());
}
