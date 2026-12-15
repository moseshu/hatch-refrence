//! The turn loop.
//!
//! ```text
//! user input ─► persist ─► maybe compact (enqueue, or extractive sync
//!   past the hard limit) ─► loop (≤ max_steps):
//!     cancelled? ─► stop (third terminal state, nothing rolled back)
//!     recall memory ─► assemble layers ─► model (cancellable)
//!       ├─ text answer ─► persist ─► done
//!       └─ tool calls ─► delegate / delegate_parallel ─► sub-agents (threads)
//!                      └ anything else ─► gate (queued approvals are reported
//!                                         back, never awaited)
//!                      ─► persist results with trust labels ─► next step
//! ```
//!
//! Moses <moseshu25@gmail.com>

use crate::assemble::{assemble, Layers};
use crate::bridge::{is_meta_call, ToolBridge};
use crate::config::{TurnContinuation, TurnIntentReview};
pub use crate::config::{AgentConfig, RecallMode, RunOptions, StepEvent};
use crate::progress::{clip, Progress, ProgressKind};
use crate::prompt;
use crate::reanchor::CallRef;
use crate::recall::memory_context;
use crate::report::{add_usage, StopReason, TurnReport};
use crate::session::SessionStore;
use crate::subagent::{self, ParentCtx, PendingHandoff};
use crate::system_prompt::stable_prefix;
use crate::unanswered;
use crate::{bridge, bridge_call};
use hatch_core::time::{fmt_local, to_rfc3339, Timestamp};
use hatch_core::tokens::estimate_tokens;
use hatch_core::{CancelToken, Result, Trust};
use hatch_llm::{ChatMessage, ChatRequest, Router, StreamSink, ToolSpec, UsageTotals};
use hatch_memory::{MemoryStore, SynthesisDoc};
use hatch_policy::{ActionClass, ApprovalQueue, ApprovalStatus, Gatekeeper};
use hatch_store::Db;
use hatch_tools::{dispatch_call, ExecutorRegistry, ImageAttachment, Registry, ToolContext};

type ModelResponseObserver<'a> = dyn FnMut(usize, &ChatRequest) + 'a;

pub struct Agent<'a> {
    pub db: &'a Db,
    pub router: &'a Router,
    pub tools: &'a Registry,
    pub executors: &'a ExecutorRegistry,
    pub gate: &'a Gatekeeper,
    pub config: AgentConfig,
}

/// A single task's in-memory verification handoff. Create a fresh value per
/// task and reuse it only for its approval continuations, never for new input.
/// No tools, permissions or budget are carried by this handle.
#[derive(Default)]
pub struct TaskEvidence(Option<ApprovalHandoff>);

struct ApprovalHandoff {
    session: String,
    origin: String,
    goal: String,
    effects: Vec<crate::verification::DirectEffect>,
    keys: Vec<String>,
    prior_reads: Vec<(std::time::Instant, crate::independent_grader::GraderEvidence)>,
    reads: Vec<(std::time::Instant, crate::independent_grader::GraderEvidence)>,
    reads_before_reminder: usize,
    remediating: bool,
    approvals: Vec<String>,
}

impl ApprovalHandoff {
    fn save(mut self, task: Option<&mut TaskEvidence>, report: &TurnReport) {
        if let Some(task) = task {
            // Initial grading is turn-local. An approval may change state
            // before the next turn; keep the existing remediation handoff only.
            if !self.remediating {
                self.reads.clear();
            }
            for id in &report.approvals {
                if !self.approvals.contains(id) {
                    self.approvals.push(id.clone());
                }
            }
            task.0 = Some(self);
        }
    }
}

impl<'a> Agent<'a> {
    fn layers(
        &self,
        query: &str,
        summary: Option<String>,
        now: &Timestamp,
        handoffs: &[PendingHandoff],
        synthesis: Option<&SynthesisDoc>,
        skill_catalog: Option<&str>,
    ) -> Result<Layers> {
        let mem = MemoryStore::with_ranking(
            self.db,
            hatch_memory::RankingConfig::from_days(self.config.salience_half_life_days),
        );
        let (profile, mut recalled) = memory_context(&mem, query, now, self.config.recall);
        recalled.extend(self.config.memory_context.iter().cloned());
        let mut spec = prompt::behavior(&self.config.user_name);
        if let Some(note) = &self.config.system_note {
            spec.push_str("\n\n");
            spec.push_str(note);
        }
        Ok(Layers {
            spec,
            // P3: the nightly synthesis, pre-rendered with its heading.
            // Trust is system content, not untrusted — see `Layers`.
            // A stale document (a claim was corrected after it was
            // generated) says so in its heading, so the model does not
            // treat superseded wording as current.
            synthesis: synthesis.map(|d| {
                let caveat = if d.stale.is_some() {
                    "; note: a memory was corrected after generation; this document may be out of date"
                } else {
                    ""
                };
                format!(
                    "## Current understanding (nightly synthesis, generated {}, from {} memories{})\n{}",
                    to_rfc3339(&d.generated_at),
                    d.source_claims,
                    caveat,
                    d.content
                )
            }),
            now_line: format!("{}, timezone {}", fmt_local(now, &self.config.tz), self.config.tz.name()),
            profile,
            recalled,
            skill_catalog: skill_catalog.map(str::to_owned),
            skills: self.config.skills.clone(),
            background: self.config.background.clone(),
            handoffs: handoffs.iter().map(|h| h.handoff.clone()).collect(),
            handoffs_tainted: handoffs.iter().any(|h| h.tainted),
            approval_statuses: None,
            summary,
            // D2: set by the turn loop on anchor steps, after `layers()`.
            plan_anchor: None,
            // Set by the turn loop in the final stretch, after `layers()`.
            step_note: None,
        })
    }

    /// Tools offered to the model: the bridge's listed set (hot tools +
    /// skill tools + find_tool / use_tool) plus `delegate*` when allowed.
    /// A skill allowlist narrows both: only allowlisted tools (and always
    /// list_skills / load_skill) are offered, and delegation is offered only
    /// when the allowlist names a delegate tool.
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        let bridge =
            ToolBridge::from_specs(bridge::allowed_specs(self.tools, &self.config.skill_tools));
        let mut specs = bridge.listed().to_vec();
        let can_delegate = self.config.skill_tools.as_ref().is_none_or(|a| {
            a.iter()
                .any(|n| n == "delegate" || n == "delegate_parallel")
        });
        if can_delegate {
            if let Some(d) = self.config.delegation.as_ref().filter(|d| d.can_delegate()) {
                specs.extend(subagent::tool_specs(d));
            }
        }
        if let Some(spec) = crate::todo::tool_spec(&self.config) {
            specs.push(spec);
        }
        specs
    }

    /// Run one user turn to completion (or until a stop condition).
    pub fn run_turn(&self, session: &str, input: &str, now: &Timestamp) -> Result<TurnReport> {
        self.run(session, input, now, RunOptions::default())
    }

    /// Like [`Agent::run_turn`], but model output is streamed to `on_delta`
    /// as it is generated (every step, including steps that end in tool calls).
    pub fn run_turn_streaming<'o>(
        &self,
        session: &str,
        input: &str,
        now: &Timestamp,
        on_delta: Option<&'o mut StreamSink<'o>>,
    ) -> Result<TurnReport> {
        self.run(
            session,
            input,
            now,
            RunOptions {
                on_delta,
                ..Default::default()
            },
        )
    }

    fn finish_cancelled(
        &self,
        sessions: &SessionStore,
        session: &str,
        mut report: TurnReport,
        cancel: &CancelToken,
        now: &Timestamp,
        emit: &dyn Fn(ProgressKind, String),
    ) -> Result<TurnReport> {
        let reason = cancel.reason().unwrap_or_else(|| "cancelled".into());
        report.stop = StopReason::Cancelled(reason.clone());
        // Keep the transcript well-formed and honest about the interruption.
        let note = format!(
            "(This turn was interrupted at step {}: {reason}. {}.)",
            report.steps,
            report.done_summary()
        );
        sessions.append(session, &ChatMessage::assistant(&note), Trust::System, now)?;
        unanswered::annotate(self.db, sessions, session, &report.approvals, now);
        emit(ProgressKind::Stopped, format!("已取消：{reason}"));
        Ok(report)
    }

    /// The turn loop with streaming, cancellation and progress reporting.
    pub fn run(
        &self,
        session: &str,
        input: &str,
        now: &Timestamp,
        opts: RunOptions<'_>,
    ) -> Result<TurnReport> {
        self.run_with_continuation(session, input, now, opts, None)
    }

    /// Run a durable turn after its recorded tool batch has been replayed.
    pub fn run_with_continuation(
        &self,
        session: &str,
        input: &str,
        now: &Timestamp,
        opts: RunOptions<'_>,
        continuation: Option<&TurnContinuation>,
    ) -> Result<TurnReport> {
        self.run_inner(session, input, now, opts, continuation, None, None, None)
    }

    /// Run with an injected L0 reviewer and optional prior user intent.
    pub fn run_with_intent_review(
        &self,
        session: &str,
        input: &str,
        now: &Timestamp,
        opts: RunOptions<'_>,
        review: TurnIntentReview<'_>,
    ) -> Result<TurnReport> {
        self.run_inner(session, input, now, opts, None, Some(review), None, None)
    }

    /// Observe the request that received a response, before its tool calls
    /// run. The step index starts at zero.
    pub fn run_with_model_observer(
        &self,
        session: &str,
        input: &str,
        now: &Timestamp,
        opts: RunOptions<'_>,
        observer: &mut ModelResponseObserver<'_>,
    ) -> Result<TurnReport> {
        self.run_inner(session, input, now, opts, None, None, Some(observer), None)
    }

    /// Run one turn of a task whose caller controls approval resumption.
    /// The handoff is consumed on entry and renewed only at another approval.
    pub fn run_task_turn(
        &self,
        session: &str,
        input: &str,
        now: &Timestamp,
        opts: RunOptions<'_>,
        task: &mut TaskEvidence,
    ) -> Result<TurnReport> {
        self.run_inner(session, input, now, opts, None, None, None, Some(task))
    }

    fn run_inner(
        &self,
        session: &str,
        input: &str,
        now: &Timestamp,
        opts: RunOptions<'_>,
        continuation: Option<&TurnContinuation>,
        intent_review: Option<TurnIntentReview<'_>>,
        mut on_model_response: Option<&mut ModelResponseObserver<'_>>,
        mut task: Option<&mut TaskEvidence>,
    ) -> Result<TurnReport> {
        let mut prior = task.as_deref_mut().and_then(|t| t.0.take());
        if let Some(saved) = &prior {
            let origin = self.config.origin.clone().unwrap_or_else(|| format!("chat:{session}"));
            if saved.session != session || saved.origin != origin {
                return Err(hatch_core::Error::Invalid("补救证据与当前任务会话不匹配".into()));
            }
        }
        if !self.config.verification_remediation {
            if let Some(saved) = &mut prior {
                saved.remediating = false;
                saved.keys.clear();
            }
        }
        let RunOptions {
            mut on_delta,
            cancel,
            observer,
            mut on_step_event,
            images,
        } = opts;
        // L0 intent gate: one stable turn id and (when on) one judge
        // for the whole turn, so verdicts cache per turn and the
        // persisted decision batches keep the turn's identity.
        let (turn_id, start_step, started_at) = match continuation {
            Some(saved) => (saved.turn_id.clone(), saved.next_step, &saved.started_at),
            None => (hatch_core::ids::random_id("turn"), 0, now),
        };
        let base_intent = crate::intent_judge::base_user_intent(
            input,
            intent_review.as_ref().and_then(|review| review.prior_user_intent),
        );
        let mut turn_intent_digest = hatch_tools::intent::intent_digest(&base_intent);
        // Answers the user gave to `ask_user` questions so far in
        // this turn: trusted clarifications of the intent, refreshed
        // once per step (see the Decision hook below).
        let mut clarifications: Vec<hatch_tools::intent::IntentClarification> = Vec::new();
        // A recovered task may have a new router. Save the balance before
        // its decision batch can be committed and later replayed.
        let output_checkpoint = (self.config.depth == 0
            && (continuation.is_some() || on_step_event.is_some())
            && self.router.remaining_output_tokens().is_some())
            .then(|| format!("turn-output:{session}:{turn_id}"));
        if let (Some(key), Some(_)) = (&output_checkpoint, continuation) {
            if let Some(saved) = self.db.meta(key)? {
                let remaining = saved.parse().map_err(|_| {
                    hatch_core::Error::Invalid("invalid saved turn output budget".into())
                })?;
                self.router.restore_output_budget(remaining);
            }
        }
        // Callers with their own continuation reserve retain control of it.
        // A one-call router can still serve an ordinary single response.
        let wrapup_reserve = self.config.depth == 0
            && self.config.reserved_model_calls == 0
            && self.router.call_limit().is_none_or(|limit| limit > 1)
            && (self.router.call_limit().is_some() || self.router.remaining_output_tokens().is_some());
        // The router's last attempt is held for the budget report for the
        // whole turn: retries, the intent judge, graders and sub-agents
        // sharing this router cannot spend it.
        let wrapup_protection = wrapup_reserve.then(|| self.router.protect_final_call());
        let default_judge = crate::intent_judge::RouterIntentJudge::new(self.router);
        let intent_judge: Option<&dyn hatch_tools::IntentJudge> =
            (self.config.intent_gate != hatch_tools::IntentGateMode::Off)
                .then(|| intent_review.map(|review| review.judge).unwrap_or(&default_judge));
        let (depth, me) = (self.config.depth, self.config.agent_id.clone());
        let emit = |kind: ProgressKind, detail: String| {
            if let Some(o) = observer {
                o(&Progress {
                    depth,
                    agent: me.clone(),
                    kind,
                    detail,
                });
            }
        };
        let sessions = SessionStore::new(self.db);
        let mut input_seq = None;
        if continuation.is_some() {
            input_seq = sessions.active(session)?.1.iter().rev().find(|row| {
                row.trust == Trust::User
                    && row.message.role == hatch_llm::Role::User
                    && row.message.text_content() == input
            }).map(|row| row.seq);
        }
        let input_seq = if let Some(seq) = input_seq {
            seq
        } else {
            let mut user_msg = ChatMessage::user(input);
            for (data, media_type) in &images {
                user_msg = user_msg.with_image(data.clone(), media_type.clone());
            }
            sessions.append_turn_input(session, &turn_id, &user_msg, now)?
        };
        let mut report = TurnReport::default();
        if cancel.is_cancelled() {
            return self.finish_cancelled(&sessions, session, report, &cancel, now, &emit);
        }
        // P3: nightly synthesis — read once per turn, before the step
        // loop, so the stable prefix cannot change mid-turn. A read
        // failure means "no synthesis", never a failed turn.
        let synthesis = hatch_memory::load_synthesis(self.db).ok().flatten();
        let budget = self.config.effective_budget();
        let skill_catalog = self
            .tools
            .skill_registry()
            .and_then(|registry| registry.scan().ok())
            .and_then(|skills| {
                hatch_tools::builtin::skills::render_skill_catalog(
                    &skills,
                    (budget / 50).min(1024),
                    self.tools.get("list_skills").is_some(),
                )
            });
        // D2: bind this turn to a plan when configured (unbound turns run as before).
        let mut turn_plan = self.config.plan_id.as_deref().and_then(|id| {
            crate::turn_plan::TurnPlan::bind(self.db, id, self.config.reanchor_every)
        });
        // §3.4: measure the stable prefix before deciding on compaction.
        // The probe layers reuse the turn's recall; handoffs are volatile
        // tail, so they are left out of the measurement. Use the
        // anchor for the next step, including on resumed turns.
        let (summary0, _) = sessions.active(session)?;
        let mut probe = self.layers(
            input,
            summary0,
            now,
            &[],
            synthesis.as_ref(),
            skill_catalog.as_deref(),
        )?;
        if let Some(p) = &turn_plan {
            probe.plan_anchor = p.anchor_for_step(start_step);
        }
        // 4 = the system-message overhead `assemble` charges to the spec.
        let prefix_tokens = 4 + estimate_tokens(&stable_prefix(&probe));
        let (compacted, requested) = self.maybe_compact(&sessions, session, now, prefix_tokens)?;
        report.compacted = compacted;
        report.compaction_requested = requested;
        // Async delegation: reconcile runs a previous process left open,
        // then collect this agent's undelivered handoffs once for the
        // whole turn — collecting per step would deliver them on step 1
        // and hide them from later steps, since delivery is exactly-once.
        let parent_ref = subagent::registry::parent_ref(depth, &me, session);
        // P1 D6: converge tasks a previous process left in `running`; best-effort, never fails a turn.
        let _ = hatch_tasks::TaskStore::new(self.db)
            .reconcile(now, hatch_tasks::DEFAULT_STALE_AFTER_SECS);
        let mut handoffs: Vec<PendingHandoff> = Vec::new();
        if let Some(d) = self.config.delegation.as_ref().filter(|d| d.is_async()) {
            subagent::reconcile_runs(self.db, d.registry.as_deref(), &parent_ref, now);
            handoffs = subagent::collect_handoffs(self.db, &parent_ref);
            // Persist each handoff into this session BEFORE marking it
            // delivered: if the process dies mid-turn, the result is in
            // history for the next turn instead of being lost. A crash
            // between append and mark re-delivers (a duplicate history
            // entry), never loses.
            for h in &handoffs {
                let trust = if h.tainted {
                    Trust::Untrusted
                } else {
                    Trust::System
                };
                sessions.append(session, &ChatMessage::user(&h.handoff), trust, now)?;
                subagent::mark_handoffs_delivered(self.db, std::slice::from_ref(&h.run_id));
            }
        }
        // D2 tracks only this agent's calls. Keep work that could run outside
        // that trace unavailable for the lifetime of a successfully bound turn.
        let plan_bound = turn_plan.is_some();
        let blocked_by_plan = |name: &str| {
            plan_bound
                && (subagent::is_delegate_call(name)
                    || subagent::is_resume_call(name)
                    || subagent::is_steer_call(name))
        };
        let mut specs = self.tool_specs();
        specs.retain(|spec| !blocked_by_plan(&spec.name));
        let origin = self
            .config
            .origin
            .clone()
            .unwrap_or_else(|| format!("chat:{session}"));
        // A skill allowlist narrows what the model may call for the rest of
        // this turn, including tools loaded mid-turn via `load_skill`.
        let mut skill_allowlist = self.config.skill_tools.clone();

        let mut retried_truncation = false;
        let mut overflow_compaction: Option<crate::compact_trigger::OverflowCompaction> = None;
        // Record only successful executions. A failed attempt leaves the
        // identity available until a retry succeeds, including via use_tool.
        let mut successful_calls: std::collections::HashMap<(String, String), usize> =
            std::collections::HashMap::new();
        let is_read_only = |name: &str| {
            self.tools.get(name).is_some_and(|t| {
                matches!(
                    t.class(),
                    ActionClass::ReadPersonal | ActionClass::FetchWeb | ActionClass::BrowseLocal
                )
            })
        };
        // Streak detection: consecutive read-only steps and
        // same-source error repeats become step notes (and, at the
        // hard threshold, a forced text-only wrap-up).
        let mut streaks = crate::streak::StreakTracker::new();
        // Last step note written to the audit log (notes repeat across
        // steps in the final stretch; audit each distinct one once).
        let mut audited_step_note: Option<String> = None;
        // Coverage evidence for the once-per-turn completeness check.
        let mut executed_effects: Vec<String> = Vec::new();
        let mut lookup_steps = 0;
        let mut completeness_checked = false;
        let mut handoff = prior.unwrap_or_else(|| ApprovalHandoff {
            session: session.into(),
            origin: origin.clone(),
            goal: input.into(),
            effects: Vec::new(),
            keys: Vec::new(),
            prior_reads: Vec::new(),
            reads: Vec::new(),
            reads_before_reminder: 0,
            remediating: false,
            approvals: Vec::new(),
        });
        for attempt_step in 0..self.config.max_steps {
            let step = start_step + attempt_step;
            if cancel.is_cancelled() {
                report.steps = attempt_step + 1;
                return self.finish_cancelled(&sessions, session, report, &cancel, now, &emit);
            }
            if self.config.reserved_model_calls > 0
                && self
                    .router
                    .remaining_calls()
                    .is_some_and(|left| left <= self.config.reserved_model_calls)
            {
                report.stop = StopReason::CallReserve;
                return Ok(report);
            }
            report.steps = attempt_step + 1;
            // Parent steering (child loops only): messages the
            // delegating agent queued mid-run land here, merged into
            // one user message before this step's context is built.
            // They are instructions from the parent — context, not
            // authorization; approval gates are unaffected.
            if let Some(queue) = &self.config.steer_queue {
                let drained: Vec<String> = {
                    let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                    q.drain(..).collect()
                };
                if !drained.is_empty() {
                    let _ = self.db.audit(
                        &format!("chat:{session}"),
                        "steer_applied",
                        &format!("{} 条补充指令", drained.len()),
                    );
                    let merged = subagent::steer::merged_steer_message(&drained);
                    sessions.append(session, &ChatMessage::user(&merged), Trust::User, now)?;
                }
            }
            emit(ProgressKind::Step, format!("第 {} 步", step + 1));
            let (mut summary, mut history) = sessions.active(session)?;
            if let Some(compacted) = &overflow_compaction {
                compacted.apply(&mut summary, &mut history);
            }
            let mut layers = self.layers(
                input,
                summary,
                now,
                &handoffs,
                synthesis.as_ref(),
                skill_catalog.as_deref(),
            )?;
            if let Some(p) = &turn_plan {
                layers.plan_anchor = p.anchor_for_step(step);
            }
            // Budget ladder: the model sees its step budget only in the
            // final stretch — a soft convergence nudge, then a hard
            // text-only final step so a turn can never end in silence
            // just because the step budget ran out mid-exploration.
            let remaining = self.config.max_steps - attempt_step;
            let last_step = remaining == 1;
            // A tripped same-source error breaker ends exploration
            // the same way the budget's last step does: tools off,
            // text-only, but with the block-report instruction.
            let wrapup = streaks.force_wrapup();
            let reserved_call = || {
                wrapup_protection
                    .as_ref()
                    .filter(|_| self.router.wrapup_due())
            };
            let final_call = reserved_call();
            let mut budget_wrapup = final_call.is_some();
            let tools_off = last_step || wrapup || budget_wrapup;
            if tools_off {
                layers.skill_catalog = None;
            }
            if budget_wrapup {
                layers.step_note = Some(crate::budget_wrapup::INSTRUCTION.into());
            } else if wrapup {
                layers.step_note = Some(crate::streak::WRAPUP_NOTE.into());
            } else if last_step {
                layers.step_note = Some(
                    "## Step budget\nThis is the last step of this turn; tools are disabled. Give the final answer directly from the evidence you have; if evidence is insufficient, say plainly what is missing — do not fabricate."
                        .into(),
                );
            } else if remaining <= 5 {
                layers.step_note = Some(format!(
                    "## Step budget reminder\nThis turn allows at most {} steps; {} remain (including this one). Stop broad exploration and organize the evidence you have to prepare an answer; when the core facts are clear, do not burn steps chasing complete certainty.",
                    self.config.max_steps, remaining
                ));
            } else if let Some(note) = streaks.take_note() {
                layers.step_note = Some(note);
            }
            // Step notes steer the model but never reach the stored
            // transcript; audit each distinct one so a trace can show
            // exactly which reminder fired on which step.
            if layers.step_note != audited_step_note {
                if let Some(note) = &layers.step_note {
                    let _ = self.db.audit(&format!("chat:{session}"), "step_note", note);
                }
                audited_step_note = layers.step_note.clone();
            }
            let approval_evidence = || {
                unanswered::approval_evidence(self.db, &origin, session, &turn_id)
            };
            let reporting_context = |layers: &Layers, history: &[crate::StoredMessage]| -> Result<_> {
                let approvals = approval_evidence()?;
                Ok(crate::budget_wrapup::assemble_report(
                    layers,
                    history,
                    budget,
                    self.config.system_note.as_deref(),
                    approvals.states.as_deref(),
                    approvals.targets.as_deref(),
                ))
            };
            let assembled = if budget_wrapup {
                reporting_context(&layers, &history)?
            } else {
                layers.approval_statuses = approval_evidence()?
                    .states
                    .as_deref()
                    .map(unanswered::status_instructions);
                assemble(&layers, &history, budget)
            };
            report.layers = assembled.layers;
            let mut tainted = assembled.tainted
                || overflow_compaction.as_ref().is_some_and(|compacted| compacted.tainted)
                || self.config.start_tainted
                || !self.config.background.is_empty()
                || layers.handoffs_tainted;
            report.tainted |= tainted;
            let mut req = ChatRequest::new(assembled.messages);
            req.tools = if tools_off { Vec::new() } else { specs.clone() };
            req.max_tokens = self.config.max_tokens;
            let w = self.config.workload;
            // Buffer candidate text until evidence checks finish. Progress events
            // still stream; completion text is emitted only after the guard.
            let mut usage = UsageTotals::default();
            let mut result = if let Some(protection) = final_call {
                protection.chat_with_usage(w, &req, Some(&cancel), &mut usage)
            } else {
                self.router.chat_with_usage(w, &req, Some(&cancel), &mut usage)
            };
            // Both router retries and the agent's empty-answer retry feed
            // into the same decision about spending the reserved call.
            let retried_empty = !budget_wrapup
                && tools_off
                && reserved_call().is_none()
                && result.as_ref().is_err_and(|error| error.is_backend());
            if retried_empty {
                req.messages.push(ChatMessage::user(
                    "Output the final answer text directly; do not leave it empty.",
                ));
                result = self.router.chat_with_usage(w, &req, Some(&cancel), &mut usage);
            }
            if !budget_wrapup
                && reserved_call().is_none()
                && self.router.remaining_calls() != Some(0)
                && overflow_compaction.is_none()
                && self.config.keep_tail_turns > 0
                && result.as_ref().is_err_and(|error| error.is_context_overflow())
            {
                if let Some((compacted, mut retry)) = crate::compact_trigger::OverflowCompaction::prepare(
                    input_seq, &layers, &history, budget, assembled.tokens,
                ) {
                    report.compacted = true;
                    report.layers = retry.layers;
                    tainted |= retry.tainted || compacted.tainted;
                    report.tainted |= tainted;
                    if retried_empty {
                        retry.messages.extend(req.messages.pop());
                    }
                    req.messages = retry.messages;
                    compacted.apply(&mut layers.summary, &mut history);
                    overflow_compaction = Some(compacted);
                    result = self.router.chat_with_usage(w, &req, Some(&cancel), &mut usage);
                }
            }
            if let (false, Some(protection), Err(error)) =
                (budget_wrapup, reserved_call(), &result)
            {
                if !error.is_cancelled() && !error.is_rate_limited() && !error.is_context_overflow() {
                    budget_wrapup = true;
                    let assembled = reporting_context(&layers, &history)?;
                    report.layers = assembled.layers;
                    report.tainted |= assembled.tainted;
                    req.messages = assembled.messages;
                    req.tools.clear();
                    result = protection.chat_with_usage(w, &req, Some(&cancel), &mut usage);
                }
            }
            let output_left = self.router.remaining_output_tokens();
            if let (Some(key), Some(remaining)) = (&output_checkpoint, output_left) {
                self.db.set_meta(key, &remaining.to_string())?;
            }
            report.model_calls += usage.calls;
            add_usage(&mut report.usage, &usage.usage());
            let resp = match result {
                Ok(r) => {
                    if budget_wrapup && !r.tool_calls.is_empty() {
                        return Ok(crate::budget_wrapup::fallback(
                            self.db, &sessions, session, report, now, &emit, output_left == Some(0),
                        ));
                    }
                    if let Some(hook) = &mut on_model_response {
                        hook(step, &req);
                    }
                    if retried_empty
                        && !budget_wrapup
                        && r.content.as_deref().is_none_or(|text| text.trim().is_empty())
                    {
                        hatch_llm::ChatResponse::text(
                            "（本轮未能生成回答：模型在最后一步返回了空文本。）",
                        )
                    } else {
                        r
                    }
                }
                Err(e) if e.is_cancelled() => {
                    return self.finish_cancelled(&sessions, session, report, &cancel, now, &emit)
                }
                Err(e) if budget_wrapup && !e.is_rate_limited() && !e.is_context_overflow() => {
                    return Ok(crate::budget_wrapup::fallback(
                        self.db, &sessions, session, report, now, &emit, output_left == Some(0),
                    ));
                }
                Err(e) if e.is_budget() => {
                    report.stop = StopReason::Budget(e.message);
                    emit(ProgressKind::Stopped, "调用预算用尽".into());
                    unanswered::annotate(self.db, &sessions, session, &report.approvals, now);
                    return Ok(report);
                }
                Err(e) if e.is_truncated() => {
                    if !retried_truncation
                        && !tools_off
                        && remaining > 1
                        && self.router.remaining_calls() != Some(0)
                    {
                        retried_truncation = true;
                        let mut note = String::from("(System note: The previous response was truncated and none of its tool calls ran. Keep earlier successful work. Retry with one small tool call.");
                        if req.tools.iter().any(|tool| tool.name == "fs_stage_text")
                            && !bridge_call::allowlist_blocks(&skill_allowlist, "fs_stage_text")
                            && !bridge_call::allowlist_blocks(&skill_allowlist, "fs_publish_text")
                        {
                            note.push_str(" For a long text file, use fs_stage_text to save one part at a time. For an existing draft, check its progress first with the same path and draft id. Use fs_publish_text once all parts are saved.");
                        }
                        note.push(')');
                        sessions.append(
                            session,
                            &ChatMessage::user(note),
                            Trust::System,
                            now,
                        )?;
                        continue;
                    }
                    report.stop = StopReason::Truncated(e.message);
                    unanswered::annotate(self.db, &sessions, session, &report.approvals, now);
                    return Ok(report);
                }
                // An empty answer mid-turn earns a nudge and another step.
                Err(e) if e.is_backend() && !tools_off => {
                    sessions.append(
                        session,
                        &ChatMessage::user(
                            "(System note: your previous reply was empty. Continue: call a tool, or give the final answer directly.)",
                        ),
                        Trust::System,
                        now,
                    )?;
                    continue;
                }
                Err(e) if retried_empty && !e.is_provider_failure() => {
                    hatch_llm::ChatResponse::text(
                        "（本轮未能生成回答：模型在最后一步返回了空文本。）",
                    )
                }
                Err(e) => {
                    report.stop = StopReason::ModelError(e.to_string());
                    emit(
                        ProgressKind::Stopped,
                        format!("模型错误：{}", clip(&e.message, 80)),
                    );
                    unanswered::annotate(self.db, &sessions, session, &report.approvals, now);
                    return Ok(report);
                }
            };
            if let Some(sink) = on_delta.as_mut() {
                for call in &resp.tool_calls {
                    sink(hatch_llm::StreamEvent::ToolCallStarted {
                        name: call.name.clone(),
                    });
                }
            }
            if resp.tool_calls.is_empty() {
                // Turn-end completeness self-check (once per turn):
                // show the model the user's request next to what it
                // actually executed, even if it only did lookups. Needs at
                // least 3 steps of headroom (check response + one
                // remediation step + final answer) and must not fight
                // a streak-forced wrap-up. The premature candidate is
                // discarded, exactly like the empty-answer nudge.
                // Main-agent turns only: coverage is judged against
                // the user's request, which only the top-level turn
                // owns; a sub-agent's brief is an intermediate
                // instruction whose result the parent reviews, and
                // re-presenting it risks redo loops on tight budgets.
                if !budget_wrapup
                    && self.config.completeness_check
                    && self.config.depth == 0
                    && !completeness_checked
                    && (!executed_effects.is_empty()
                        || !handoff.approvals.is_empty()
                        || !report.approvals.is_empty()
                        || lookup_steps >= crate::completeness::MIN_LOOKUP_STEPS)
                    && remaining >= 3
                    && !wrapup
                {
                    completeness_checked = true;
                    let mut self_check_effects = Vec::new();
                    let mut seen_approvals = std::collections::HashSet::new();
                    if !handoff.approvals.is_empty() || !report.approvals.is_empty() {
                        let queue = ApprovalQueue::new(self.db);
                        for id in handoff.approvals.iter().chain(report.approvals.iter()) {
                            if !seen_approvals.insert(id.as_str()) {
                                continue;
                            }
                            if let Ok(a) = queue.get(id) {
                                let title_clean: String = hatch_core::secrets::redact(&a.title)
                                    .split_whitespace()
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                let label = if title_clean.is_empty() {
                                    a.kind.clone()
                                } else {
                                    let clipped = clip(&title_clean, 120);
                                    let quoted = serde_json::to_string(&clipped)
                                        .unwrap_or_else(|_| format!("\"{clipped}\""));
                                    format!("{} 标题={quoted}", a.kind)
                                };
                                let summary = match a.status {
                                    ApprovalStatus::Executed => format!(
                                        "{label}（审批 {}：已批准并执行）",
                                        a.id
                                    ),
                                    ApprovalStatus::Failed => format!(
                                        "{label}（审批 {}：执行失败） (execution failed)",
                                        a.id
                                    ),
                                    ApprovalStatus::Pending => format!(
                                        "{label}（审批 {}：待审批，尚未执行）",
                                        a.id
                                    ),
                                    ApprovalStatus::Approved => format!(
                                        "{label}（审批 {}：已批准，等待执行）",
                                        a.id
                                    ),
                                    ApprovalStatus::NeedsReview => format!(
                                        "{label}（审批 {}：执行结果不明，需人工核对）",
                                        a.id
                                    ),
                                    ApprovalStatus::Rejected
                                    | ApprovalStatus::Expired
                                    | ApprovalStatus::Invalidated => format!(
                                        "{label}（审批 {}：未执行，状态 {}）",
                                        a.id,
                                        a.status.as_str()
                                    ),
                                };
                                self_check_effects.push(summary);
                            }
                        }
                    }
                    self_check_effects.extend(executed_effects.iter().cloned());
                    let note = crate::completeness::completeness_note(
                        &handoff.goal,
                        &self_check_effects,
                    );
                    let _ = self
                        .db
                        .audit(&format!("chat:{session}"), "completeness_check", &note);
                    sessions.append(session, &ChatMessage::user(&note), Trust::System, now)?;
                    continue;
                }
                let candidate = resp.content.unwrap_or_default();
                let decision = crate::verification::check(
                    self,
                    &crate::verification::CheckInput {
                        session,
                        turn_id: &turn_id,
                        goal: &handoff.goal,
                        task_approvals: &handoff.approvals,
                        candidate: &candidate,
                        direct_effects: &handoff.effects,
                        remediating: handoff.remediating,
                        remediation_keys: &handoff.keys,
                        prior_readbacks: &handoff.prior_reads,
                        readbacks: &handoff.reads,
                        reads_before_reminder: handoff.reads_before_reminder,
                        now,
                        cancel: &cancel,
                    },
                    &mut report,
                )?;
                if decision.blocked && self.config.verification_remediation {
                    use crate::verification_remediation as vr;
                    let verdict = vr::evaluate(
                        &decision.blockers,
                        &vr::Trigger {
                            remaining_steps: remaining,
                            tools_off,
                            budget_wrapup,
                            depth: self.config.depth,
                            pending_approvals: decision.pending,
                            already_remediated: handoff.remediating,
                            remaining_calls: self.router.remaining_calls(),
                            reserved_calls: self.config.reserved_model_calls,
                        },
                    );
                    match verdict {
                        vr::Decision::Remediate => {
                            // Do not retry the same grade without new evidence. Retain
                            // earlier observations so the grader can see conflicts.
                            handoff.reads_before_reminder = handoff.reads.len();
                            // Refresh reads only. Writes and questions stay deduplicated.
                            successful_calls.retain(|(name, _), _| {
                                name == hatch_tools::builtin::ask_user::ASK_KIND || !is_read_only(name)
                            });
                            handoff.remediating = true;
                            // Explicit tasks may only discharge their own effects.
                            if task.is_none() {
                                handoff.keys = decision.blockers.iter()
                                    .filter_map(|b| b.key.clone()).collect();
                            }
                            let note = vr::remediation_note(&handoff.goal, &decision.blockers);
                            let _ = self.db.audit(
                                &format!("chat:{session}"),
                                "verification_remediation",
                                &note,
                            );
                            sessions.append(
                                session,
                                &ChatMessage::user(&note),
                                Trust::System,
                                now,
                            )?;
                            continue;
                        }
                        vr::Decision::Skip(reason) => {
                            let _ = self.db.audit(
                                &format!("chat:{session}"),
                                "verification_remediation_skipped",
                                &format!("{reason:?}"),
                            );
                        }
                    }
                }
                if decision.pending > 0 {
                    handoff.save(task, &report);
                }
                let text = decision.text.unwrap_or_else(|| candidate.clone());
                if let Some(sink) = on_delta.as_mut() {
                    sink(hatch_llm::StreamEvent::TextDelta(text.clone()));
                    sink(hatch_llm::StreamEvent::Done);
                }
                sessions.append(session, &ChatMessage::assistant(&text), Trust::System, now)?;
                // M0: the durable-unit hook sees the answer too, so a
                // recorded turn ends with exactly one terminal event.
                if let Some(hook) = on_step_event.as_mut() {
                    hook(StepEvent::Answer {
                        step,
                        candidate,
                        text: text.clone(),
                    });
                }
                emit(ProgressKind::Answer, clip(&text, 80));
                report.answer = Some(text.clone());
                report.stop = if budget_wrapup {
                    crate::budget_wrapup::stop(output_left == Some(0))
                } else if decision.blocked {
                    StopReason::VerificationBlocked(text.clone())
                } else {
                    StopReason::Answered
                };
                unanswered::annotate(self.db, &sessions, session, &report.approvals, now);
                return Ok(report);
            }
            // L0: answers the user gave to `ask_user` questions so
            // far in this turn are trusted clarifications of the
            // intent (see `answered_clarifications`): the judge sees
            // the input plus the answers, and the turn's intent
            // digest moves with them, so a verdict cached for the
            // bare input is never reused after an answer. With no
            // answers the intent is exactly the input, as before.
            // Refreshed once per step, before the batch is decided.
            let mut effective_intent = base_intent.clone();
            if self.config.intent_gate != hatch_tools::IntentGateMode::Off {
                if let Ok(fresh) = hatch_tools::builtin::ask_user::answered_clarifications(
                    self.db, &origin, &turn_id, started_at,
                ) {
                    clarifications = fresh;
                }
                effective_intent = hatch_tools::intent::compose_intent(&base_intent, &clarifications);
                turn_intent_digest = hatch_tools::intent::intent_digest(&effective_intent);
            }
            // M0: the decision batch is recorded BEFORE any call is
            // dispatched, so a worker killed mid-step resumes from the
            // recorded batch instead of re-asking the model.
            if let Some(hook) = on_step_event.as_mut() {
                hook(StepEvent::Decision {
                    step,
                    calls: resp.tool_calls.clone(),
                    turn_id: turn_id.clone(),
                    intent_digest: turn_intent_digest.clone(),
                    intent_text: effective_intent.clone(),
                    tainted,
                });
            }
            sessions.append(
                session,
                &ChatMessage::assistant_tools(
                    resp.content.clone().unwrap_or_default(),
                    resp.tool_calls.clone(),
                ),
                Trust::System,
                now,
            )?;
            let mut observed: Vec<(String, serde_json::Value, String, bool)> = Vec::new();
            let mut did_lookup = false;
            for (i, call) in resp.tool_calls.iter().enumerate() {
                if cancel.is_cancelled() {
                    for rest in &resp.tool_calls[i..] {
                        sessions.append(
                            session,
                            &ChatMessage::tool(&rest.id, "已取消，未执行。"),
                            Trust::System,
                            now,
                        )?;
                    }
                    return self.finish_cancelled(&sessions, session, report, &cancel, now, &emit);
                }
                emit(
                    ProgressKind::ToolCall,
                    format!("{} {}", call.name, clip(&call.arguments.to_string(), 80)),
                );
                // Enforce the skill allowlist even for tools the model calls
                // after a skill was loaded mid-turn (specs were fixed at
                // turn start, so the check has to happen here too). A
                // bridged call is reported under the tool it ran.
                let blocked_by_skill = bridge_call::allowlist_blocks(&skill_allowlist, &call.name);
                let plan_refused = blocked_by_plan(&call.name);
                let blocked = blocked_by_skill || plan_refused;
                let ask = hatch_tools::builtin::ask_user::ASK_KIND;
                let repeat_question = self.config.repeat_ask_user
                    && (call.name == ask
                        || (call.name == bridge::USE_TOOL
                            && call.arguments["name"].as_str().map(str::trim) == Some(ask)));
                // Exact-duplicate circuit breaker: an identical call that
                // already succeeded this turn is intercepted, not re-run.
                // A repeat after an error stays allowed (transient retry).
                // A bridged call's execution identity is the inner tool:
                // duplicate detection, intent records and direct-effect
                // accounting must not depend on the calling convention.
                let effective_call = if call.name == bridge::USE_TOOL {
                    bridge::parse_use_call(&call.arguments).ok().map(|(name, arguments)| {
                        hatch_llm::ToolCall { id: call.id.clone(), name, arguments }
                    })
                } else {
                    None
                };
                let identity = effective_call.as_ref().unwrap_or(call);
                let dup_key = (identity.name.clone(), canonical_args(&identity.arguments));
                let dup_of = if repeat_question {
                    None
                } else {
                    successful_calls.get(&dup_key).copied()
                };
                let ctx = ToolContext {
                    db: self.db,
                    now: *now,
                    tz: self.config.tz,
                    user_email: self.config.user_email.clone(),
                    user_name: self.config.user_name.clone(),
                    origin: origin.clone(),
                    turn_id: turn_id.clone(),
                    tainted,
                    call_id: if repeat_question {
                        // Each invocation gets its own approval even when the
                        // model reuses its tool-call identifier.
                        format!("{step}:{i}:{}", call.id)
                    } else {
                        call.id.clone()
                    },
                    cancel: cancel.clone(),
                    intent_review: intent_judge.map(|j| hatch_tools::IntentReview {
                        judge: j,
                        intent: effective_intent.clone(),
                        turn_id: turn_id.clone(),
                        context_missing: false,
                        mode: self.config.intent_gate,
                    }),
                };
                let effect_intent = if dup_of.is_some() || plan_refused {
                    None
                } else {
                    crate::verification::intent(self, session, identity, now)?
                };
                let mut reported_name = call.name.clone();
                let (content, trust, approvals, image): (
                    String,
                    Trust,
                    Vec<String>,
                    Option<ImageAttachment>,
                ) = if plan_refused {
                    (
                        format!(
                            "ERROR: {} is unavailable while this turn is bound to a plan.",
                            call.name
                        ),
                        Trust::System,
                        Vec::new(),
                        None,
                    )
                } else if let Some(first_step) = dup_of {
                    (
                        format!(
                            "This call exactly duplicates step {} (same tool, same arguments); intercepted and not executed. Change the search terms or arguments, or answer directly from what you already have.",
                            first_step + 1
                        ),
                        Trust::System,
                        Vec::new(),
                        None,
                    )
                } else if blocked_by_skill {
                    (
                        bridge_call::skill_refusal(&skill_allowlist, &call.name),
                        Trust::System,
                        Vec::new(),
                        None,
                    )
                } else if crate::todo::is_todo_call(&call.name) && self.config.todo_tools {
                    let out = crate::todo::handle_todo_call(call);
                    let _ =
                        self.db
                            .audit(&format!("chat:{session}"), "todo_write", &out.audit_detail);
                    if let Some(detail) = out.progress_detail {
                        emit(ProgressKind::Todo, detail);
                    }
                    (out.content, Trust::System, Vec::new(), None)
                } else if subagent::is_cancel_call(&call.name) && self.config.delegation.is_some() {
                    let h = subagent::handle_cancel_call(self, call, &parent_ref);
                    report.subagents.extend(h.runs);
                    (h.content, h.trust, h.approvals, None)
                } else if subagent::is_steer_call(&call.name) && self.config.delegation.is_some() {
                    let h = subagent::handle_steer_call(self, call, &parent_ref);
                    report.subagents.extend(h.runs);
                    (h.content, h.trust, h.approvals, None)
                } else if let Some(t) =
                    subagent::handle_pause_or_resume(self, call, &parent_ref, &mut report.subagents)
                {
                    (t.0, t.1, t.2, None)
                } else if subagent::is_delegate_call(&call.name) && self.config.delegation.is_some()
                {
                    let pc = ParentCtx {
                        session,
                        tainted,
                        cancel: &cancel,
                        now,
                        observer,
                    };
                    let h = if self
                        .config
                        .delegation
                        .as_ref()
                        .is_some_and(|d| d.is_async())
                    {
                        subagent::handle_call_async(self, call, &pc)
                    } else {
                        subagent::handle_call(self, call, &pc)
                    };
                    report.subagents.extend(h.runs);
                    (h.content, h.trust, h.approvals, None)
                } else if is_meta_call(&call.name) {
                    let (c, t, a, reported, image) = bridge_call::bridge_call(
                        self.tools,
                        self.executors,
                        self.gate,
                        call,
                        &skill_allowlist,
                        &ctx,
                    );
                    reported_name = reported;
                    (c, t, a, image)
                } else {
                    let out = dispatch_call(self.tools, self.executors, self.gate, call, &ctx);
                    (
                        out.content,
                        out.trust,
                        out.approval_id.into_iter().collect(),
                        out.image,
                    )
                };
                // One structured execution state for intent settling,
                // duplicate identity and direct-effect accounting: a
                // bridge refusal ("call it directly"), a skill/plan
                // refusal, or a queued approval ran nothing, so it
                // must leave no executed record and must not block
                // the corrected retry as a duplicate.
                let executed = reported_name == identity.name
                    && approvals.is_empty()
                    && !blocked
                    && !plan_refused;
                crate::verification::settle_intent(
                    self,
                    session,
                    effect_intent.as_deref(),
                    &content,
                    !executed,
                    now,
                )?;
                if dup_of.is_none()
                    && !repeat_question
                    && executed
                    && !hatch_tools::verification::result_reports_error(&content)
                {
                    successful_calls.insert(dup_key, step);
                }
                // A `load_skill` result starts with a machine-readable marker
                // line (`SKILL_LOADED\t<name>\t<tool,tool>`); adopt its
                // allowlist for the rest of this turn (union with any earlier
                // one). Only that first line is parsed: the skill body after
                // it is never a tool list, and an empty list restricts nothing.
                if call.name == "load_skill" {
                    if let Some((name, tools)) = hatch_tools::builtin::skills::parse_skill_loaded(&content) {
                        if !tools.is_empty() {
                            let entry = skill_allowlist.get_or_insert_with(Vec::new);
                            for t in &tools {
                                if !entry.contains(t) {
                                    entry.push(t.clone());
                                }
                            }
                            emit(
                                ProgressKind::ToolCall,
                                format!("技能 {name} 已加载，工具限定为：{}", tools.join("、")),
                            );
                        }
                    }
                }
                if let Some(p) = &mut turn_plan {
                    if !blocked {
                        p.note_call(CallRef::with_args(
                            &reported_name,
                            Some(call.arguments.clone()),
                            self.tools.get(&reported_name).map(|t| t.class()),
                        ));
                    }
                }
                if executed
                    && dup_of.is_none()
                    && !content.starts_with("ERROR:")
                    && self
                        .tools
                        .get(&reported_name)
                        .is_some_and(|t| hatch_tools::verification::requires_evidence(t.class()))
                {
                    // State changed: re-reading afterwards is a fresh
                    // observation, not a duplicate call. Write calls keep
                    // their duplicate protection.
                    successful_calls.retain(|(name, _), _| !is_read_only(name));
                    // Preserve superseded post-write observations as pre-write
                    // baselines, then clear post-write reads so a new write
                    // always requires a fresh post-write readback.
                    for (at, mut obs) in handoff.reads.drain(..) {
                        obs.id = format!("pre-read-{}", handoff.prior_reads.len() + 1);
                        if !obs
                            .source
                            .starts_with(crate::independent_grader::PRE_WRITE_READ_PREFIX)
                        {
                            obs.source = format!(
                                "{}{}",
                                crate::independent_grader::PRE_WRITE_READ_PREFIX,
                                obs.source
                            );
                        }
                        handoff.prior_reads.push((at, obs));
                    }
                    handoff.reads_before_reminder = 0;
                    handoff.effects.push(crate::verification::DirectEffect {
                        key: effect_intent,
                        tool: reported_name.clone(),
                        arguments: identity.arguments.clone(),
                        output: content.clone(),
                    });
                }
                report.tool_calls.push(reported_name.clone());
                let read_only = is_read_only(&reported_name);
                // Use dispatched observations, never candidates or transcript history.
                if read_only
                    && executed
                    && dup_of.is_none()
                    && reported_name != hatch_tools::builtin::ask_user::ASK_KIND
                    && !content.trim().is_empty()
                    && !hatch_tools::verification::result_reports_error(&content)
                {
                    if handoff.remediating || !handoff.effects.is_empty() {
                        let evidence = crate::independent_grader::GraderEvidence {
                            id: format!("read-{}", handoff.reads.len() + 1),
                            source: reported_name.clone(),
                            after_effect_count: Some(handoff.effects.len()),
                            value: serde_json::Value::String(hatch_core::secrets::redact(&content)),
                        };
                        handoff.reads.push((std::time::Instant::now(), evidence));
                    } else {
                        let evidence = crate::independent_grader::GraderEvidence {
                            id: format!("pre-read-{}", handoff.prior_reads.len() + 1),
                            source: format!(
                                "{}{}",
                                crate::independent_grader::PRE_WRITE_READ_PREFIX,
                                reported_name
                            ),
                            after_effect_count: Some(handoff.effects.len()),
                            value: serde_json::Value::String(hatch_core::secrets::redact(&content)),
                        };
                        handoff
                            .prior_reads
                            .push((std::time::Instant::now(), evidence));
                    }
                }
                did_lookup |= read_only && dup_of.is_none() && !blocked;
                observed.push((
                    reported_name.clone(),
                    call.arguments.clone(),
                    content.clone(),
                    read_only,
                ));
                // Record dispatched side-effecting actions for the
                // turn-end completeness check. Intercepted duplicates,
                // blocked calls, and approval proposals never executed
                // directly (approvals are summarized from trusted
                // runtime records without raw call arguments).
                if dup_of.is_none()
                    && !blocked
                    && approvals.is_empty()
                    && executed_effects.len() < crate::completeness::MAX_RECORDED_EFFECTS
                    && self
                        .tools
                        .get(&reported_name)
                        .is_some_and(|t| crate::completeness::is_side_effecting(t.class()))
                {
                    executed_effects.push(crate::completeness::effect_summary(
                        &reported_name,
                        &call.arguments.to_string(),
                        hatch_tools::verification::result_reports_error(&content),
                    ));
                }
                for id in approvals {
                    if !report.approvals.contains(&id) {
                        report.approvals.push(id);
                    }
                }
                if trust == Trust::Untrusted {
                    tainted = true;
                    report.tainted = true;
                }
                emit(
                    ProgressKind::ToolResult,
                    format!("{} → {}", call.name, clip(&content, 60)),
                );
                let shot = image.map(|i| (i.data, i.media_type));
                let result_msg = ChatMessage::tool(&call.id, &content).with_optional_image(shot);
                sessions.append(session, &result_msg, trust, now)?;
                // M0: the observation is recorded right after it lands
                // in the session, so request and observation stay paired
                // even if the worker dies on the very next call.
                if let Some(hook) = on_step_event.as_mut() {
                    hook(StepEvent::Result {
                        step,
                        call_id: call.id.clone(),
                        tool: reported_name.clone(),
                        content: content.clone(),
                        trust,
                    });
                }
            }
            if did_lookup {
                lookup_steps += 1;
            }
            let observed_refs: Vec<crate::streak::ObservedCall> = observed
                .iter()
                .map(|(n, a, c, r)| crate::streak::ObservedCall {
                    name: n,
                    arguments: a,
                    content: c,
                    read_only: *r,
                })
                .collect();
            streaks.observe_step(&observed_refs);
            if let Some(p) = &turn_plan {
                let drift = p.after_step();
                report.plan = Some(p.report(drift.as_ref().map(|d| d.reason.as_str())));
                if let Some(d) = drift {
                    report.stop = crate::turn_plan::stop_on_drift(
                        self.db,
                        &sessions,
                        session,
                        &report.approvals,
                        p.plan_id(),
                        &d,
                        now,
                    )?;
                    return Ok(report);
                }
            }
            if self.config.yield_on_approval || self.config.yield_on_approval_kind.is_some() {
                let queue = ApprovalQueue::new(self.db);
                for id in &report.approvals {
                    let approval = queue.get(id)?;
                    if approval.status == ApprovalStatus::Pending
                        && approval.origin == origin
                        && approval.turn_id == turn_id
                        && (self.config.yield_on_approval
                            || self.config.yield_on_approval_kind == Some(approval.kind.as_str()))
                    {
                        report.stop = StopReason::AwaitingApproval;
                        handoff.save(task, &report);
                        return Ok(report);
                    }
                }
            }
        }
        emit(
            ProgressKind::Stopped,
            format!("达到步数上限 {}", self.config.max_steps),
        );
        unanswered::annotate(self.db, &sessions, session, &report.approvals, now);
        Ok(report)
    }
}

/// Canonical form of tool arguments for exact-duplicate detection:
/// object keys sorted recursively, so key order never hides a repeat.
fn canonical_args(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_args(&map[*k])
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        serde_json::Value::Array(items) => {
            format!(
                "[{}]",
                items
                    .iter()
                    .map(canonical_args)
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        other => other.to_string(),
    }
}
