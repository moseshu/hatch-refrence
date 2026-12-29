//! A scheduled prompt job never applies a write twice because a run of
//! its firing was interrupted and retried (fifteenth audit P0-2), driven
//! through the real engine and prompt worker: a write that took effect
//! before the run failed or was cancelled is not applied again by the
//! retry, whatever happened between them (manual runs, more of them than
//! any history window, many other conversations). A firing that completed
//! does not hold back the next one. The tool is a stand-in counter with
//! no mail or calendar meaning.
//!
//! Nor when recording how a run ended fails part-way (sixteenth audit
//! P0-2), or the database was written by a version that kept no record of
//! its firings (P0-3).

use chrono_tz::Tz;
use hatch_agent::SessionStore;
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_core::{CancelToken, Result};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, Role, Router, ToolCall, ToolSpec};
use hatch_policy::{ActionClass, AttentionPolicy, PolicyConfig};
use hatch_scheduler::{Engine, JobStore, NewJob, RunStatus, Trigger, TIMEOUT_REASON};
use hatch_store::Db;
use hatch_office::office_registry;
use hatch_tools::{ExecutorRegistry, Tool, ToolContext, ToolOutput};
use hatch_workers::prompt_job::KIND;
use hatch_workers::PromptWorker;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// The verification mode is read from the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

const TZ: Tz = chrono_tz::UTC;
const JOB: &str = "tally-daily";

fn ts(s: &str) -> Timestamp {
    parse_rfc3339(s).unwrap()
}

/// Adds one entry to a team tally, counting its runs. When armed, the
/// first run after arming stops the job run right after the write took
/// effect, the way a timeout or a daemon shutdown would.
struct Tally {
    runs: Arc<AtomicUsize>,
    interrupt: Arc<Mutex<Option<(CancelToken, &'static str)>>>,
}

impl Tool for Tally {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tally_add".into(),
            description: "Add one entry to the team tally.".into(),
            parameters: json!({"type": "object", "properties": {"entry": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteFile
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if let Some((stop, why)) = self.interrupt.lock().unwrap().take() {
            stop.cancel(why);
        }
        Ok(ToolOutput::system("added"))
    }
}

struct World {
    proposal: bool,
    db: Db,
    /// Tally writes that took effect.
    runs: Arc<AtomicUsize>,
    /// The next turn asks for the write (once); otherwise it only answers.
    write: Arc<AtomicBool>,
    interrupt: Arc<Mutex<Option<(CancelToken, &'static str)>>>,
}

impl World {
    fn new() -> World {
        Self::with_proposal(false)
    }

    fn with_proposal(proposal: bool) -> World {
        let db = Db::open_in_memory().unwrap();
        let mut job = NewJob::new(JOB, KIND, "daily 09:00");
        job.params = json!({"prompt": "把今天的条目记入团队账本。"});
        job.scope = vec![ActionClass::WriteFile.as_str().to_string()];
        if proposal {
            job.params = json!({"prompt": "发邮件给 test@example.org 标题 daily 正文 close。"});
            job.scope = vec![ActionClass::SendMessage.as_str().into()];
        }
        JobStore::new(&db)
            .add(&job, &ts("2027-03-01T08:00:00Z"), &TZ)
            .unwrap();
        World {
            proposal,
            db,
            runs: Arc::new(AtomicUsize::new(0)),
            write: Arc::new(AtomicBool::new(false)),
            interrupt: Arc::new(Mutex::new(None)),
        }
    }

    fn engine(&self) -> Engine<'_> {
        let write = self.write.clone();
        let proposal = self.proposal;
        // A turn's first request asks for the write when armed; any other
        // request (after a tool result, or unarmed) is answered in words.
        let model = Arc::new(FnModel::new("m", move |req| {
            let opening = req.messages.last().is_some_and(|m| m.role == Role::User);
            if opening && write.swap(false, Ordering::SeqCst) {
                if proposal {
                    return Ok(ChatResponse::calls(vec![ToolCall {
                        id: "p1".into(),
                        name: "propose_email".into(),
                        arguments: json!({"to":["test@example.org"],"subject":"daily","body":"close"}),
                    }]));
                }
                return Ok(ChatResponse::calls(vec![ToolCall {
                    id: "w1".into(),
                    name: "tally_add".into(),
                    arguments: json!({"entry": "daily close"}),
                }]));
            }
            Ok(ChatResponse::text("好了。"))
        }));
        let worker = PromptWorker {
            router: Some(Arc::new(move || Ok(Router::single(model.clone())))),
            policy: PolicyConfig::default(),
            executors: Arc::new(ExecutorRegistry::new()),
            tools: office_registry().with(Arc::new(Tally {
                runs: self.runs.clone(),
                interrupt: self.interrupt.clone(),
            })),
            attention: AttentionPolicy {
                tz: TZ,
                ..Default::default()
            },
            user_name: "Alex".into(),
            user_email: "alex@corp.example".into(),
            max_steps: 4,
            max_tokens: None,
            skills: vec![],
            skill_tools: None,
        };
        let engine = Engine::new(&self.db, TZ).with_heartbeat_secs(0);
        if proposal {
            engine.register(KIND, Arc::new(FailAfterProposal(worker)))
        } else {
            engine.register(KIND, Arc::new(worker))
        }
    }

    /// The scheduled run at 09:00 writes, then is stopped as `why` says.
    fn interrupted_firing(&self, why: &'static str) -> RunStatus {
        let stop = CancelToken::new();
        *self.interrupt.lock().unwrap() = Some((stop.clone(), why));
        self.write.store(true, Ordering::SeqCst);
        let r = self.engine().tick(&ts("2027-03-01T09:00:30Z"), &stop).unwrap();
        assert_eq!(self.runs.load(Ordering::SeqCst), 1, "the first run did not write");
        r.runs[0].status
    }

    /// Manual runs that only answer.
    fn manual_reads(&self, n: usize) {
        for _ in 0..n {
            let r = self
                .engine()
                .run_now(JOB, &ts("2027-03-01T09:02:00Z"), &CancelToken::new())
                .unwrap();
            assert_eq!(r.status, RunStatus::Ok);
        }
    }

    /// The scheduled run at `at` asks for the write again.
    fn writing_tick(&self, at: &str) -> (Trigger, RunStatus) {
        self.write.store(true, Ordering::SeqCst);
        let r = self.engine().tick(&ts(at), &CancelToken::new()).unwrap();
        (r.runs[0].trigger, r.runs[0].status)
    }

    /// Whether the job's conversation shows a write refused as already
    /// carried out.
    fn refused_as_done(&self) -> bool {
        let job = JobStore::new(&self.db).get(JOB).unwrap();
        let session = JobStore::new(&self.db).conversation(&job.id).unwrap().unwrap();
        SessionStore::new(&self.db)
            .transcript(&session)
            .unwrap()
            .iter()
            .any(|r| r.content.contains("already carried out"))
    }
}

fn locked<T>(f: impl FnOnce() -> T) -> T {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    f()
}

#[test]
fn a_cancelled_firing_is_resumed_without_writing_again_after_a_manual_run() {
    locked(|| {
        let w = World::new();
        assert_eq!(w.interrupted_firing("daemon stopping"), RunStatus::Cancelled);
        w.manual_reads(1);
        let (trigger, _) = w.writing_tick("2027-03-01T09:10:00Z");
        assert_eq!(trigger, Trigger::Retry, "the manual run answered the cancelled firing");
        assert_eq!(w.runs.load(Ordering::SeqCst), 1, "the resumed firing wrote again");
        assert!(w.refused_as_done());
    })
}

#[test]
fn a_failed_firing_is_retried_without_writing_again_past_any_history_window() {
    locked(|| {
        let w = World::new();
        assert_eq!(w.interrupted_firing(TIMEOUT_REASON), RunStatus::Failed);
        w.manual_reads(60);
        let (trigger, _) = w.writing_tick("2027-03-01T09:10:00Z");
        assert_eq!(trigger, Trigger::Retry);
        assert_eq!(w.runs.load(Ordering::SeqCst), 1, "the retry wrote again");
        assert!(w.refused_as_done());
    })
}

#[test]
fn a_failed_firing_is_retried_in_its_own_conversation_among_many() {
    locked(|| {
        let w = World::new();
        assert_eq!(w.interrupted_firing(TIMEOUT_REASON), RunStatus::Failed);
        let sessions = SessionStore::new(&w.db);
        for _ in 0..250 {
            sessions.create("other", &ts("2027-03-01T09:03:00Z")).unwrap();
        }
        let (trigger, _) = w.writing_tick("2027-03-01T09:10:00Z");
        assert_eq!(trigger, Trigger::Retry);
        assert_eq!(w.runs.load(Ordering::SeqCst), 1, "the retry wrote again");
        assert!(w.refused_as_done());
    })
}

#[test]
fn a_completed_firing_does_not_hold_back_the_next_one() {
    locked(|| {
        let w = World::new();
        assert_eq!(w.interrupted_firing(TIMEOUT_REASON), RunStatus::Failed);
        assert_eq!(
            w.writing_tick("2027-03-01T09:10:00Z"),
            (Trigger::Retry, RunStatus::Ok)
        );
        assert_eq!(
            w.writing_tick("2027-03-02T09:00:30Z"),
            (Trigger::Scheduled, RunStatus::Ok)
        );
        assert_eq!(w.runs.load(Ordering::SeqCst), 2, "the next day's write was held back");
    })
}

/// Sixteenth audit P0-2: the storage fails while a run that took effect
/// records how it ended (its run record, its firing, or the job's next
/// firing). Nothing of the ending is recorded, so after a restart the
/// firing is retried as the same operation and its write is not applied
/// again; the next firing is still its own.
#[test]
fn a_run_whose_ending_could_not_be_recorded_is_retried_as_the_same_operation() {
    locked(|| {
        for (case, fault) in [
            ("recording the run", "BEFORE UPDATE OF status ON job_runs"),
            ("closing the firing", "BEFORE DELETE ON job_firings"),
            ("advancing the schedule", "BEFORE UPDATE OF next_run_at ON jobs"),
        ] {
            let w = World::new();
            w.db.conn()
                .execute_batch(&format!(
                    "CREATE TEMP TRIGGER injected {fault} BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END;"
                ))
                .unwrap();
            w.write.store(true, Ordering::SeqCst);
            let ended = w
                .engine()
                .tick(&ts("2027-03-01T09:00:30Z"), &CancelToken::new());
            assert!(ended.is_err(), "{case}: the fault was not hit: {ended:?}");
            assert_eq!(w.runs.load(Ordering::SeqCst), 1, "{case}");
            w.db.conn().execute_batch("DROP TRIGGER injected;").unwrap();
            // The process restarts.
            JobStore::new(&w.db)
                .reap_interrupted(&ts("2027-03-01T09:01:00Z"))
                .unwrap();
            assert_eq!(
                w.writing_tick("2027-03-01T09:01:30Z"),
                (Trigger::Retry, RunStatus::Ok),
                "{case}"
            );
            assert_eq!(w.runs.load(Ordering::SeqCst), 1, "{case}: the write ran again");
            assert!(w.refused_as_done(), "{case}");
            assert_eq!(
                w.writing_tick("2027-03-02T09:00:30Z"),
                (Trigger::Scheduled, RunStatus::Ok),
                "{case}"
            );
            assert_eq!(w.runs.load(Ordering::SeqCst), 2, "{case}: the next firing was held back");
        }
    })
}

/// Sixteenth audit P0-3: a database written by the version before, which
/// kept no record of firings or of the job's conversation, with a firing
/// whose run wrote and then failed or was cancelled. Opened by this
/// version, its firing keeps the operation its runs carried out, so the
/// retry does not write again.
#[test]
fn an_unfinished_firing_from_before_the_upgrade_is_resumed_as_the_same_operation() {
    locked(|| {
        for ending in [TIMEOUT_REASON, "daemon stopping"] {
            let w = World::new();
            w.interrupted_firing(ending);
            w.db.conn()
                .execute_batch("DROP TABLE job_firings; DROP TABLE job_conversations;")
                .unwrap();
            w.db.migrate().unwrap();
            let (trigger, _) = w.writing_tick("2027-03-01T09:10:00Z");
            assert_eq!(trigger, Trigger::Retry, "{ending}");
            assert_eq!(w.runs.load(Ordering::SeqCst), 1, "{ending}: the retry wrote again");
            assert!(w.refused_as_done(), "{ending}");
        }
    })
}

#[test]
fn a_retry_missing_its_firing_recovers_the_original_write() {
    locked(|| {
        let w = World::new();
        assert_eq!(w.interrupted_firing(TIMEOUT_REASON), RunStatus::Failed);
        w.db.conn().execute_batch("DELETE FROM job_firings; DELETE FROM job_conversations;").unwrap();
        assert_eq!(w.writing_tick("2027-03-01T09:03:00Z").0, Trigger::Retry);
        assert_eq!(w.runs.load(Ordering::SeqCst), 1);
    })
}

/// Emulate losing the run after the worker committed the proposal.
struct FailAfterProposal(PromptWorker);

impl hatch_scheduler::JobHandler for FailAfterProposal {
    fn run(&self, ctx: &hatch_scheduler::JobContext) -> Result<hatch_scheduler::JobOutcome> {
        let outcome = self.0.run(ctx)?;
        if ctx.trigger == Trigger::Scheduled {
            return Err(hatch_core::Error::Invalid("injected failure".into()));
        }
        Ok(outcome)
    }
}

struct CountSend(Arc<AtomicUsize>, &'static str);

impl hatch_tools::ActionExecutor for CountSend {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["mail", "me"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "send_email"
    }
    fn execute(&self, _: &Value, _: &hatch_tools::ExecContext) -> Result<String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(self.1.into())
    }
}

#[test]
fn retry_reports_the_original_proposal_and_effect_without_resubmitting() {
    locked(|| {
        for (reply, expected) in [
            (None, "尚未执行"),
            (Some("sent"), "状态 executed"),
            (Some(r#"{"isError":true,"message":"partial"}"#), "可能已部分生效"),
        ] {
            let w = World::with_proposal(true);
            let q = hatch_policy::ApprovalQueue::new(&w.db);
            assert_eq!(w.writing_tick("2027-03-01T09:00:30Z"), (Trigger::Scheduled, RunStatus::Failed));
            let original = q.list(None).unwrap().pop().unwrap();
            if let Some(text) = reply {
                let now = ts("2027-03-01T09:01:00Z");
                q.decide(&original.id, true, "ok", &now).unwrap();
                let reg = ExecutorRegistry::new().with(Arc::new(CountSend(w.runs.clone(), text)));
                hatch_tools::execute_approved(&w.db, &reg, &original.id, &now).unwrap();
            }
            let jobs = JobStore::new(&w.db);
            let job = jobs.get(JOB).unwrap();
            let session = jobs.conversation(&job.id).unwrap().unwrap();
            let transcript = || SessionStore::new(&w.db).transcript(&session).unwrap();
            let n = transcript().len();
            assert_eq!(w.writing_tick("2027-03-01T09:10:00Z"), (Trigger::Retry, RunStatus::Ok));
            let rows = transcript();
            let retry = &rows[n..];
            assert!(retry.iter().any(|r| r.content.contains(&original.id) && r.content.contains(expected)),
                    "missing {expected}: {:?}", retry.iter().map(|r| &r.content).collect::<Vec<_>>());
            assert!(!retry.iter().any(|r| r.content.contains("unclear_operation")));
            if reply.is_none() || reply == Some("sent") {
                assert!(!retry.iter().any(|r| r.content.contains("execution failed")));
            }
            assert_eq!(q.list(None).unwrap().len(), 1);
            assert_eq!(w.runs.load(Ordering::SeqCst), usize::from(reply.is_some()));
            // A manual run and tomorrow's firing each get their own approval.
            w.write.store(true, Ordering::SeqCst);
            w.engine().run_now(JOB, &ts("2027-03-01T10:00:00Z"), &CancelToken::new()).unwrap();
            assert_eq!(q.list(None).unwrap().len(), 2);
            assert_eq!(w.writing_tick("2027-03-02T09:00:30Z").0, Trigger::Scheduled);
            assert_eq!(q.list(None).unwrap().len(), 3);
        }
    });
}
