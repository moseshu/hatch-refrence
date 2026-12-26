//! Workload routing with a fallback ladder and a hard call budget.
//!
//! Each workload (main chat, mail triage, drafting, compaction, memory flush)
//! maps to an ordered chain of models. For each model in the chain:
//! transient errors get exactly one retry, then the router moves to the next
//! model. A configured call budget is checked *before* every attempt (failed
//! attempts count too) so a misbehaving loop cannot burn through credits.

use crate::stream::{emit_response, StreamEvent, StreamSink};
use crate::error::MAX_RETRY_AFTER;
use crate::types::{ChatModel, ChatRequest, ChatResponse, Usage};
use crate::{LlmError, LlmErrorKind};
pub use crate::workload::Workload;
use hatch_core::CancelToken;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub struct UsageRecord {
    pub workload: Workload,
    pub model: String,
    pub usage: Usage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageTotals {
    /// Attempts made, including failed ones.
    pub calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
}

impl UsageTotals {
    pub fn usage(&self) -> Usage {
        Usage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            cached_tokens: self.cached_tokens,
            reasoning_tokens: self.reasoning_tokens,
        }
    }

    fn record_attempt(&mut self, result: &Result<ChatResponse, LlmError>) {
        self.calls += 1;
        let usage = match result {
            Ok(response) => Some(response.usage),
            Err(error) => error.usage,
        };
        if let Some(usage) = usage {
            self.prompt_tokens += usage.prompt_tokens;
            self.completion_tokens += usage.completion_tokens;
            self.cached_tokens += usage.cached_tokens;
            self.reasoning_tokens += usage.reasoning_tokens;
        }
    }
}

/// Per-workload prompt-cache behaviour, aggregated from successful calls
/// only. `hit_ratio` is `cached_tokens / prompt_tokens` — a ratio of what
/// the provider *reported* as served from cache, never a claim about
/// cache placement or TTL expiry, which providers do not expose.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WorkloadCacheStats {
    /// Successful calls recorded for this workload.
    pub calls: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub total_tokens: u64,
    pub hit_ratio: f64,
}

/// What triggered a ladder step. Classified from the error the backend
/// returned (see [`classify_trigger`]) — a heuristic over the existing
/// error kind + message text, not provider semantics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LadderTrigger {
    /// 4xx / bad request / refused parameters.
    #[default]
    RefusedParams,
    /// Timeout / network failure.
    Timeout,
    /// 5xx / server-side failure.
    ServerError,
    /// The backend answered with no text and no tool calls.
    EmptyAnswer,
}

impl LadderTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            LadderTrigger::RefusedParams => "refused_params",
            LadderTrigger::Timeout => "timeout",
            LadderTrigger::ServerError => "server_error",
            LadderTrigger::EmptyAnswer => "empty_answer",
        }
    }

    pub fn parse(s: &str) -> Option<LadderTrigger> {
        match s {
            "refused_params" => Some(LadderTrigger::RefusedParams),
            "timeout" => Some(LadderTrigger::Timeout),
            "server_error" => Some(LadderTrigger::ServerError),
            "empty_answer" => Some(LadderTrigger::EmptyAnswer),
            _ => None,
        }
    }
}

/// What the ladder does at one level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LadderAction {
    /// Retry the same model once (only meaningful for transient errors),
    /// then move to the next model.
    #[default]
    RetrySame,
    /// Skip the retry: move straight to the next model in the chain.
    NextModel,
    /// Stop here: return the error, do not try another model.
    Stop,
}

impl LadderAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            LadderAction::RetrySame => "retry_same",
            LadderAction::NextModel => "next_model",
            LadderAction::Stop => "stop",
        }
    }

    pub fn parse(s: &str) -> Option<LadderAction> {
        match s {
            "retry_same" => Some(LadderAction::RetrySame),
            "next_model" => Some(LadderAction::NextModel),
            "stop" => Some(LadderAction::Stop),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FallbackRule {
    pub trigger: LadderTrigger,
    pub action: LadderAction,
}

/// The fallback ladder, per workload. The default is conservative: a
/// refused-params or server error retries the same model once (transient
/// only) and then moves on; an empty answer stops outright instead of
/// burning a second model's call on a backend that produced nothing.
/// The default never switches provider — the chain a workload is
/// configured with is the chain it walks; switching provider needs an
/// explicit `[[routing.fallback]]` entry.
#[derive(Clone, Debug)]
pub struct FallbackTable {
    rules: HashMap<Workload, Vec<FallbackRule>>,
}

impl Default for FallbackTable {
    fn default() -> Self {
        let rules = vec![
            FallbackRule { trigger: LadderTrigger::RefusedParams, action: LadderAction::NextModel },
            FallbackRule { trigger: LadderTrigger::Timeout, action: LadderAction::RetrySame },
            FallbackRule { trigger: LadderTrigger::ServerError, action: LadderAction::RetrySame },
            FallbackRule { trigger: LadderTrigger::EmptyAnswer, action: LadderAction::Stop },
        ];
        FallbackTable { rules: Workload::ALL.into_iter().map(|w| (w, rules.clone())).collect() }
    }
}

impl FallbackTable {
    pub fn new(rules: HashMap<Workload, Vec<FallbackRule>>) -> Self {
        FallbackTable { rules }
    }

    /// Layer overrides for one workload onto the default ladder: rules
    /// for triggers not mentioned keep their default action.
    pub fn with_rules(mut self, w: Workload, overrides: Vec<FallbackRule>) -> Self {
        let base = self.rules.entry(w).or_insert_with(|| FallbackTable::default().rules.remove(&w).unwrap_or_default());
        for o in overrides {
            if let Some(existing) = base.iter_mut().find(|r| r.trigger == o.trigger) {
                existing.action = o.action;
            } else {
                base.push(o);
            }
        }
        self
    }

    pub fn action_for(&self, w: Workload, trigger: LadderTrigger) -> LadderAction {
        self.rules
            .get(&w)
            .and_then(|rs| rs.iter().find(|r| r.trigger == trigger))
            .map(|r| r.action)
            .unwrap_or_else(|| FallbackTable::default().action_for(w, trigger))
    }
}

/// Heuristic classification of an error into a ladder trigger, from the
/// error kind and message text. Timeouts and 5xx both arrive as
/// [`LlmErrorKind::Transient`], so the message decides between them;
/// anything transient without a marker is treated as a timeout. A 429
/// keeps the timeout rung it had as a transient error, and a context
/// overflow keeps the refused-params rung it had as a rejected request.
pub fn classify_trigger(e: &LlmError) -> LadderTrigger {
    match e.kind {
        LlmErrorKind::RateLimited(_) => return LadderTrigger::Timeout,
        LlmErrorKind::ContextOverflow => return LadderTrigger::RefusedParams,
        _ => {}
    }
    let m = e.message.to_lowercase();
    if m.contains("timeout")
        || m.contains("timed out")
        || m.contains("deadline")
        || m.contains("connection")
    {
        return LadderTrigger::Timeout;
    }
    if m.contains("500")
        || m.contains("502")
        || m.contains("503")
        || m.contains("504")
        || m.contains("5xx")
        || m.contains("server error")
        || m.contains("internal error")
        || m.contains("overloaded")
    {
        return LadderTrigger::ServerError;
    }
    match e.kind {
        LlmErrorKind::Permanent => LadderTrigger::RefusedParams,
        LlmErrorKind::Transient => LadderTrigger::Timeout,
        _ => LadderTrigger::ServerError,
    }
}

/// An answer with no text and no tool calls is unusable, not a success.
fn is_empty_answer(r: &ChatResponse) -> bool {
    r.content.as_deref().map(str::trim).unwrap_or("").is_empty() && r.tool_calls.is_empty()
}

/// Called with every request the router is about to send (once per
/// logical call, before retries and fallbacks). See [`Router::observe_requests`].
pub type RequestObserver = Arc<dyn Fn(Workload, &ChatRequest) + Send + Sync>;

/// Observes individual provider attempts, including retries and failures.
pub type ExchangeObserver =
    Arc<dyn Fn(Workload, &ChatRequest, &str, &Result<ChatResponse, LlmError>) + Send + Sync>;

/// Called before every provider attempt of a run whose calls are accounted
/// for outside the router. An error refuses the attempt.
pub type CallCharge = Arc<dyn Fn() -> Result<(), LlmError> + Send + Sync>;

/// What one [`CallCap`] holds the router to.
struct Hold {
    id: u64,
    /// The value `used` may not pass.
    cap: Option<u64>,
    charge: Option<CallCharge>,
}

#[derive(Default)]
struct CallBudget {
    /// Attempts charged to the current run's `max_calls`.
    used: u64,
    /// Every [`CallCap`] in force, in no particular order.
    holds: Vec<Hold>,
    next_hold: u64,
    /// Attempts over the router's lifetime, for usage reports. Unlike
    /// `used`, never reset when an independent run begins.
    attempts: u64,
    /// Provider attempts taken but not yet observed, budgeted or not.
    in_flight: usize,
    final_call_guards: usize,
    output_limit: Option<u64>,
    output_used: u64,
    output_in_flight: u64,
    output_final_spent: bool,
    auxiliary: UsageTotals,
}

impl CallBudget {
    /// The tightest of the router's own limit and the caps in force.
    fn limit(&self, max: Option<u64>) -> Option<u64> {
        self.holds.iter().filter_map(|hold| hold.cap).chain(max).min()
    }

    fn remaining_output(&self) -> Option<u64> {
        self.output_limit.map(|limit| {
            if self.output_final_spent { 0 } else { limit.saturating_sub(self.output_used) }
        })
    }

    fn reserve(&self) -> u64 {
        self.output_limit.map_or(0, |limit| (limit / 3).min(1024))
    }

    fn output_wrapup_due(&self) -> bool {
        self.remaining_output().is_some_and(|left| left <= self.reserve())
    }

    fn allows(&self, max: u64, final_call: bool) -> bool {
        let remaining = max.saturating_sub(self.used);
        if final_call {
            self.final_call_guards > 0 && remaining > 0
                && (remaining == 1 || self.output_wrapup_due())
        } else {
            remaining > u64::from(self.final_call_guards > 0)
        }
    }
}

/// Holds back the last provider attempt until the final report or the end
/// of the turn. Overlapping guards protect the same router budget.
pub struct CallProtection<'r> {
    router: &'r Router,
}

impl CallProtection<'_> {
    /// Spend the final attempt once, without retries or model fallback.
    pub fn chat(
        &self,
        w: Workload,
        req: &ChatRequest,
        cancel: Option<&CancelToken>,
    ) -> Result<ChatResponse, LlmError> {
        self.chat_with_usage(w, req, cancel, &mut UsageTotals::default())
    }

    pub fn chat_with_usage(
        &self,
        w: Workload,
        req: &ChatRequest,
        cancel: Option<&CancelToken>,
        usage: &mut UsageTotals,
    ) -> Result<ChatResponse, LlmError> {
        self.router.final_chat(w, req, cancel, usage)
    }
}

impl Drop for CallProtection<'_> {
    fn drop(&mut self) {
        self.router.call_budget.lock().unwrap().final_call_guards -= 1;
    }
}

/// Bounds the attempts of one run (see [`Router::cap_calls`]) until it is
/// dropped. Overlapping ones may end in any order.
pub struct CallCap<'r> {
    router: &'r Router,
    id: u64,
}

impl Drop for CallCap<'_> {
    fn drop(&mut self) {
        let mut budget = self.router.call_budget.lock().unwrap_or_else(|p| p.into_inner());
        budget.holds.retain(|hold| hold.id != self.id);
    }
}

/// One provider attempt between `take_call` and the end of its handling.
/// Released on every exit path, including errors and unwinding.
struct InFlight<'r> {
    router: &'r Router,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut budget = self.router.call_budget.lock().unwrap_or_else(|p| p.into_inner());
        budget.in_flight -= 1;
    }
}

pub struct Router {
    routes: HashMap<Workload, Vec<Arc<dyn ChatModel>>>,
    observers: Mutex<Vec<RequestObserver>>,
    exchange_observers: Mutex<Vec<ExchangeObserver>>,
    default_chain: Vec<Arc<dyn ChatModel>>,
    records: Mutex<Vec<UsageRecord>>,
    attempt_usage: Mutex<Usage>,
    events: Mutex<Vec<String>>,
    call_budget: Mutex<CallBudget>,
    /// Model worker threads of cancellable attempts, including ones whose
    /// caller was cancelled and already returned (see `crate::cancel`).
    workers: crate::cancel::Workers,
    /// How long `begin_independent_run` waits for such workers to end.
    worker_drain: Duration,
    max_calls: Option<u64>,
    default_max_tokens: Option<u32>,
    grader_max_tokens: NonZeroU32,
    default_reasoning_effort: Option<String>,
    backoff: Duration,
    retry_empty_answer: bool,
    /// Prompt-cache TTL per workload (seconds). Only Anthropic honours it.
    cache_ttl: HashMap<Workload, u64>,
    fallback: FallbackTable,
}

impl Router {
    pub fn new(default_chain: Vec<Arc<dyn ChatModel>>) -> Self {
        Router {
            routes: HashMap::new(),
            observers: Mutex::new(Vec::new()),
            exchange_observers: Mutex::new(Vec::new()),
            default_chain,
            records: Mutex::new(Vec::new()),
            attempt_usage: Mutex::new(Usage::default()),
            events: Mutex::new(Vec::new()),
            call_budget: Mutex::new(CallBudget::default()),
            workers: Default::default(),
            worker_drain: Self::WORKER_DRAIN,
            max_calls: None,
            default_max_tokens: None,
            grader_max_tokens: Self::default_grader_max_tokens(),
            default_reasoning_effort: None,
            backoff: Duration::from_millis(800),
            retry_empty_answer: true,
            cache_ttl: HashMap::new(),
            fallback: FallbackTable::default(),
        }
    }

    /// Single-model router, handy in tests.
    pub fn single(model: Arc<dyn ChatModel>) -> Self {
        Self::new(vec![model]).with_backoff(Duration::ZERO)
    }

    pub fn route(mut self, w: Workload, chain: Vec<Arc<dyn ChatModel>>) -> Self {
        self.routes.insert(w, chain);
        self
    }

    /// Longer than a provider request's own default timeout (120 s), so a
    /// call abandoned on cancellation normally ends within it.
    pub const WORKER_DRAIN: Duration = Duration::from_secs(150);

    /// How long [`Router::begin_independent_run`] waits for model calls
    /// abandoned on cancellation to end before refusing.
    pub fn with_worker_drain(mut self, wait: Duration) -> Self {
        self.worker_drain = wait;
        self
    }

    pub fn with_max_calls(mut self, n: u64) -> Self {
        self.max_calls = Some(n);
        self
    }

    /// Cumulative task output, including reasoning already in completion_tokens.
    pub fn with_max_output_tokens(mut self, limit: u64) -> Self {
        self.call_budget.get_mut().unwrap().output_limit = Some(limit);
        self
    }

    pub fn remaining_output_tokens(&self) -> Option<u64> {
        self.call_budget.lock().unwrap().remaining_output()
    }

    pub fn auxiliary_totals(&self) -> UsageTotals {
        self.call_budget.lock().unwrap().auxiliary
    }

    /// Restore a durable turn on a fresh router, without refunding a live one.
    pub fn restore_output_budget(&self, remaining: u64) {
        let mut budget = self.call_budget.lock().unwrap();
        if let Some(limit) = budget.output_limit {
            budget.output_used = budget.output_used.max(limit.saturating_sub(remaining));
        }
    }

    /// Start an independent run on this router: the call and output
    /// budget starts over as on a fresh router, while usage records,
    /// observers and routes stay. For harnesses that replay several
    /// independent user requests on one router, so each request gets the
    /// budget the daemon gives a run (it builds a router per run) instead
    /// of whatever earlier requests left. `totals()` keeps counting every
    /// attempt across runs.
    ///
    /// Every provider attempt of the earlier run must have ended. One the
    /// router is still handling, or a reserved final call, refuses at once:
    /// that run has not ended. A model call whose caller was cancelled
    /// returned to it at once but may still be running on its worker
    /// thread; the new run waits for it (up to `with_worker_drain`, default
    /// [`Router::WORKER_DRAIN`]) and is refused if it is still running, so
    /// a late call never overlaps the next run. Its answer is discarded and
    /// its attempt stays charged to the run that made it.
    pub fn begin_independent_run(&self) -> Result<(), LlmError> {
        let busy = |b: &CallBudget| {
            b.final_call_guards > 0 || b.in_flight > 0 || b.output_in_flight > 0 || !b.holds.is_empty()
        };
        let refused = || {
            LlmError::permanent("上一次运行仍在进行（有在途调用或预留的最后一次调用），不能开始新的独立运行")
        };
        if busy(&self.call_budget.lock().unwrap()) {
            return Err(refused());
        }
        if !self.workers.wait_idle(self.worker_drain) {
            return Err(LlmError::permanent(
                "上一次运行被取消的模型调用仍未结束，不能开始新的独立运行",
            ));
        }
        let mut budget = self.call_budget.lock().unwrap();
        if busy(&budget) || self.workers.running() > 0 {
            return Err(refused());
        }
        budget.used = 0;
        budget.output_used = 0;
        budget.output_final_spent = false;
        Ok(())
    }

    pub fn wrapup_due(&self) -> bool {
        let budget = self.call_budget.lock().unwrap();
        let calls = budget.limit(self.max_calls).map(|max| max.saturating_sub(budget.used));
        calls != Some(0) && budget.remaining_output() != Some(0)
            && (calls == Some(1) || budget.output_wrapup_due())
    }

    /// Allow at most `calls` more attempts while the returned guard is held:
    /// what one run has left of a budget that outlives the router (a durable
    /// task's). Checked before every attempt like the router's own limit, so
    /// tool loops, retries, fallbacks and auxiliary workloads all count. A
    /// tighter limit already in force stays in force.
    pub fn cap_calls(&self, calls: u64) -> CallCap<'_> {
        self.hold(Some(calls), None)
    }

    /// Like [`Router::cap_calls`], and `charge` runs before every attempt:
    /// a call that was not accounted for is not made, so a process that
    /// dies at any point has never made more calls than it recorded.
    /// `calls` = `None` only accounts.
    pub fn charge_calls(&self, calls: Option<u64>, charge: CallCharge) -> CallCap<'_> {
        self.hold(calls, Some(charge))
    }

    fn hold(&self, calls: Option<u64>, charge: Option<CallCharge>) -> CallCap<'_> {
        let mut budget = self.call_budget.lock().unwrap();
        let id = budget.next_hold;
        budget.next_hold += 1;
        let cap = calls.map(|calls| budget.used.saturating_add(calls));
        budget.holds.push(Hold { id, cap, charge });
        CallCap { router: self, id }
    }

    /// Whether the caller holds a [`CallCap`] with a limit: it decides
    /// itself what happens when the calls run out.
    pub fn capped(&self) -> bool {
        self.call_budget.lock().unwrap().holds.iter().any(|hold| hold.cap.is_some())
    }

    /// Maximum model request attempts for this router, including retries.
    pub fn call_limit(&self) -> Option<u64> {
        self.max_calls
    }

    /// Independent semantic grading has a separate per-request reasoning and JSON budget.
    pub fn default_grader_max_tokens() -> NonZeroU32 {
        NonZeroU32::new(16_384).unwrap()
    }

    pub fn with_grader_max_tokens(mut self, limit: NonZeroU32) -> Self {
        self.grader_max_tokens = limit;
        self
    }

    pub fn grader_max_tokens(&self) -> u32 {
        self.grader_max_tokens.get()
    }

    pub fn with_default_max_tokens(mut self, n: u32) -> Self {
        self.default_max_tokens = Some(n);
        self
    }

    /// Default `reasoning_effort` for requests that do not set one.
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.default_reasoning_effort = Some(effort.into());
        self
    }

    pub fn with_backoff(mut self, d: Duration) -> Self {
        self.backoff = d;
        self
    }

    /// Disable the blind retry on an empty answer for strict offline judging.
    pub fn without_empty_answer_retry(mut self) -> Self {
        self.retry_empty_answer = false;
        self
    }

    /// Prompt-cache TTL (seconds) for one workload. Only Anthropic
    /// honours it; other providers ignore the value. Validated upstream
    /// to 300 or 3600 — the only TTLs Anthropic accepts.
    pub fn with_cache_ttl(mut self, w: Workload, secs: u64) -> Self {
        self.cache_ttl.insert(w, secs);
        self
    }

    pub fn cache_ttl_for(&self, w: Workload) -> Option<u64> {
        self.cache_ttl.get(&w).copied()
    }

    /// Replace the fallback ladder (default: see [`FallbackTable`]).
    pub fn with_fallback_table(mut self, table: FallbackTable) -> Self {
        self.fallback = table;
        self
    }

    pub fn chain(&self, w: Workload) -> &[Arc<dyn ChatModel>] {
        self.routes.get(&w).map(Vec::as_slice).unwrap_or(&self.default_chain)
    }

    /// Context window of the model that will actually run this
    /// workload's turns: the first model in the chain. `None` when it
    /// declares none — the caller falls back to the absolute budget
    /// only (§3.4). A later model in the ladder does not count: the
    /// turn runs on the first unless it fails.
    pub fn context_window(&self, w: Workload) -> Option<usize> {
        self.chain(w).first().and_then(|m| m.context_window())
    }

    // Reserve the whole allowance before sending. Concurrent attempts can
    // only spend the unreserved balance. Recompute on every retry/fallback.
    fn take_call(
        &self,
        req: &mut ChatRequest,
        final_call: bool,
        auxiliary: bool,
    ) -> Result<InFlight<'_>, LlmError> {
        let (attempt, charges, took_final) = self.admit(req, final_call, auxiliary)?;
        // Outside the lock: a charge may wait for a database.
        for charge in charges {
            if let Err(error) = charge() {
                let mut budget = self.call_budget.lock().unwrap();
                budget.used -= 1;
                budget.attempts -= 1;
                if budget.output_limit.is_some() && !auxiliary {
                    budget.output_in_flight -= u64::from(req.max_tokens.expect("bounded attempt"));
                }
                if took_final {
                    budget.output_final_spent = false;
                }
                return Err(error);
            }
        }
        Ok(attempt)
    }

    /// Reserve everything the attempt may use. Also returns what to charge
    /// it to, and whether it took the one final answer the output allowance
    /// keeps back.
    fn admit(
        &self,
        req: &mut ChatRequest,
        final_call: bool,
        auxiliary: bool,
    ) -> Result<(InFlight<'_>, Vec<CallCharge>, bool), LlmError> {
        let mut budget = self.call_budget.lock().unwrap();
        let limit = budget.limit(self.max_calls);
        if let Some(max) = limit {
            if !budget.allows(max, final_call) {
                return Err(LlmError::budget(format!("call budget of {max} exhausted")));
            }
        }
        let mut took_final = false;
        if let Some(left) = budget.remaining_output().filter(|_| !auxiliary) {
            let protected = budget.final_call_guards > 0 && !final_call;
            let reserve = if protected { budget.reserve() } else { 0 };
            let available = left.saturating_sub(budget.output_in_flight).saturating_sub(reserve);
            let cap = available.min(u64::from(req.max_tokens.unwrap_or(u32::MAX)));
            if cap == 0 || (final_call && limit.is_none() && !budget.output_wrapup_due()) {
                return Err(LlmError::budget("output token budget exhausted"));
            }
            // Not set yet, or nothing would have been left to give out.
            if final_call && budget.output_wrapup_due() {
                budget.output_final_spent = true;
                took_final = true;
            }
            req.max_tokens = Some(cap as u32);
            budget.output_in_flight += cap;
        }
        budget.used += 1;
        budget.attempts += 1;
        budget.in_flight += 1;
        let charges = budget.holds.iter().filter_map(|hold| hold.charge.clone()).collect();
        Ok((InFlight { router: self }, charges, took_final))
    }

    /// Protect the last attempt of a bounded router from ordinary calls,
    /// including retries, streaming fallbacks and auxiliary workloads.
    pub fn protect_final_call(&self) -> CallProtection<'_> {
        self.call_budget.lock().unwrap().final_call_guards += 1;
        CallProtection { router: self }
    }

    /// Register an observer for outgoing requests. Used by evaluations to
    /// see exactly what context reached the model; it never changes the
    /// request.
    pub fn observe_requests(&self, f: RequestObserver) {
        match self.observers.lock() {
            Ok(mut g) => g.push(f),
            Err(p) => p.into_inner().push(f),
        }
    }

    fn notify(&self, w: Workload, req: &ChatRequest) {
        hatch_core::audit::json("model.messages", &req.messages);
        hatch_core::audit::json("model.tools", &req.tools);
        let observers: Vec<RequestObserver> = match self.observers.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };
        for f in observers {
            f(w, req);
        }
    }

    pub fn observe_exchanges(&self, observer: ExchangeObserver) {
        self.exchange_observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(observer);
    }

    fn observe_attempt(
        &self,
        workload: Workload,
        request: &ChatRequest,
        model: &Arc<dyn ChatModel>,
        response: &Result<ChatResponse, LlmError>,
        auxiliary: bool,
    ) -> Result<(), LlmError> {
        if let Ok(reply) = response {
            let channel = if workload == Workload::Draft { "draft" } else { "model.reply" };
            if let Some(text) = &reply.content {
                hatch_core::audit::observe(channel, text);
            }
            hatch_core::audit::json("model.tool_calls", &reply.tool_calls);
        }
        let mut exceeded = false;
        let usage = match response {
            Ok(response) => Some(response.usage),
            Err(error) => error.usage,
        };
        {
            let mut budget = self.call_budget.lock().unwrap();
            if auxiliary {
                budget.auxiliary.record_attempt(response);
            } else if budget.output_limit.is_some() {
                let reserved = u64::from(request.max_tokens.expect("bounded attempt"));
                budget.output_in_flight -= reserved;
                let reported = usage.map_or(0, |u| u.completion_tokens);
                // A generated response without metering cannot safely refund
                // its allocation. Transport failures may have no output.
                let generated = response.is_ok() || response.as_ref().is_err_and(|e| e.is_truncated());
                let charge = if reported == 0 && generated { reserved } else { reported };
                budget.output_used = budget.output_used.saturating_add(charge);
                exceeded = reported > reserved;
            }
        }
        if let Some(usage) = usage {
            let mut total = self.attempt_usage.lock().unwrap();
            total.prompt_tokens += usage.prompt_tokens;
            total.completion_tokens += usage.completion_tokens;
            total.cached_tokens += usage.cached_tokens;
            total.reasoning_tokens += usage.reasoning_tokens;
        }
        let observers = self.exchange_observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if !observers.is_empty() {
            let model_name = model.name();
            for observer in observers {
                observer(workload, request, &model_name, response);
            }
        }
        // Preserve actual usage and exchange evidence, but never dispatch
        // tool calls from a provider that exceeded the allocated output.
        if exceeded {
            return Err(LlmError::budget("provider exceeded output token allowance").with_usage(usage));
        }
        Ok(())
    }

    fn prepare(&self, w: Workload, req: &ChatRequest) -> ChatRequest {
        let mut req = req.clone();
        if req.max_tokens.is_none() {
            req.max_tokens = self.default_max_tokens;
        }
        if req.reasoning_effort.is_none() {
            req.reasoning_effort = self.default_reasoning_effort.clone();
        }
        if req.cache_ttl_secs.is_none() {
            req.cache_ttl_secs = self.cache_ttl.get(&w).copied();
        }
        req
    }

    fn record(&self, w: Workload, model: &Arc<dyn ChatModel>, mut r: ChatResponse) -> ChatResponse {
        if r.model.is_empty() {
            r.model = model.name();
        }
        self.records.lock().unwrap().push(UsageRecord { workload: w, model: model.name(), usage: r.usage });
        r
    }

    fn chain_for(&self, w: Workload) -> Result<&[Arc<dyn ChatModel>], LlmError> {
        let chain = self.chain(w);
        if chain.is_empty() {
            return Err(LlmError::permanent(format!("no model configured for workload {}", w.as_str())));
        }
        Ok(chain)
    }

    /// One attempt against `model`, cancellable when a token is given.
    fn attempt(
        model: &Arc<dyn ChatModel>,
        req: &ChatRequest,
        cancel: Option<&CancelToken>,
        sink: Option<&mut StreamSink<'_>>,
        workers: &crate::cancel::Workers,
    ) -> Result<ChatResponse, LlmError> {
        match (cancel, sink) {
            (Some(t), s) => crate::cancel::call(model, req, t, s, workers),
            (None, Some(s)) => model.chat_stream(req, s),
            (None, None) => model.chat(req),
        }
    }

    fn check(cancel: Option<&CancelToken>) -> Result<(), LlmError> {
        match cancel {
            Some(t) if t.is_cancelled() => Err(LlmError::cancelled(t.reason().unwrap_or_else(|| "cancelled".into()))),
            _ => Ok(()),
        }
    }

    fn pause(delay: Duration, cancel: Option<&CancelToken>) -> Result<(), LlmError> {
        match cancel {
            Some(t) => {
                t.sleep(delay);
                Self::check(cancel)
            }
            None => {
                std::thread::sleep(delay);
                Ok(())
            }
        }
    }

    /// Handle directives before advancing a chain whose models may share a
    /// gateway. Context overflow goes back to the caller for compaction.
    fn retry_provider_error(
        &self,
        workload: Workload,
        error: &LlmError,
        retried: bool,
        cancel: Option<&CancelToken>,
    ) -> Result<bool, LlmError> {
        if error.is_context_overflow() {
            return Err(error.clone());
        }
        let LlmErrorKind::RateLimited(delay) = error.kind else {
            return Ok(false);
        };
        let budget_allows_retry = || {
            let budget = self.call_budget.lock().unwrap();
            budget.limit(self.max_calls).is_none_or(|max| budget.allows(max, false))
        };
        if delay > MAX_RETRY_AFTER
            || retried
            || !budget_allows_retry()
            || self.fallback.action_for(workload, LadderTrigger::Timeout) != LadderAction::RetrySame
        {
            self.event(format!("{}: stopping after {}", workload.as_str(), error.message));
            return Err(error.clone());
        }
        self.event(format!("{}: waiting to retry after {}", workload.as_str(), error.message));
        Self::pause(delay.max(self.backoff), cancel)?;
        Ok(true)
    }

    pub fn chat(&self, w: Workload, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.chat_with(w, req, None)
    }

    /// [`Router::chat`] that stops as soon as `cancel` fires (no retries or
    /// fallbacks after a cancellation).
    pub fn chat_with(
        &self,
        w: Workload,
        req: &ChatRequest,
        cancel: Option<&CancelToken>,
    ) -> Result<ChatResponse, LlmError> {
        self.chat_with_usage(w, req, cancel, &mut UsageTotals::default())
    }

    /// Accumulate usage for this request, including failed attempts, without
    /// attributing concurrent requests on the same router to this caller.
    pub fn chat_with_usage(
        &self,
        w: Workload,
        req: &ChatRequest,
        cancel: Option<&CancelToken>,
        usage: &mut UsageTotals,
    ) -> Result<ChatResponse, LlmError> {
        self.chat_inner(w, req, cancel, usage, w == Workload::Compaction)
    }

    /// Reviews share routing and the attempt limit, with separate output accounting.
    pub fn chat_review(&self, req: &ChatRequest, cancel: &CancelToken) -> Result<ChatResponse, LlmError> {
        self.chat_inner(Workload::Main, req, Some(cancel), &mut UsageTotals::default(), true)
    }

    fn chat_inner(
        &self,
        w: Workload,
        req: &ChatRequest,
        cancel: Option<&CancelToken>,
        usage: &mut UsageTotals,
        auxiliary: bool,
    ) -> Result<ChatResponse, LlmError> {
        let chain = self.chain_for(w)?;
        let mut req = self.prepare(w, req);
        let requested_cap = req.max_tokens;
        let mut notified = false;
        let mut last = LlmError::permanent("no attempt made");
        for (level, model) in chain.iter().enumerate() {
            let level = level + 1;
            let mut retried = false;
            loop {
                Self::check(cancel)?;
                req.max_tokens = requested_cap;
                let _attempt = self.take_call(&mut req, false, auxiliary)?;
                if !notified {
                    self.notify(w, &req);
                    notified = true;
                }
                let result = Self::attempt(model, &req, cancel, None, &self.workers);
                usage.record_attempt(&result);
                self.observe_attempt(w, &req, model, &result, auxiliary)?;
                match result {
                    Ok(r) if is_empty_answer(&r) && !retried && self.retry_empty_answer => {
                        // One blind retry: empty answers are often
                        // stochastic (thinking models on tools-free
                        // requests). A second empty stops as Backend.
                        retried = true;
                        self.event(format!(
                            "ladder {} level={} empty_answer: {} returned an empty answer, retrying once",
                            w.as_str(),
                            level,
                            model.name()
                        ));
                        continue;
                    }
                    Ok(r) if is_empty_answer(&r) => {
                        self.event(format!(
                            "ladder {} level={} empty_answer: {} returned an empty answer, stopping (BackendError)",
                            w.as_str(),
                            level,
                            model.name()
                        ));
                        return Err(LlmError::backend(format!("{} returned an empty answer", model.name())));
                    }
                    Ok(r) => return Ok(self.record(w, model, r)),
                    Err(e) if e.is_cancelled() || e.is_truncated() => return Err(e),
                    Err(e) => {
                        if self.retry_provider_error(w, &e, retried, cancel)? {
                            retried = true;
                            continue;
                        }
                        let trigger = classify_trigger(&e);
                        let action = self.fallback.action_for(w, trigger);
                        match action {
                            LadderAction::Stop => {
                                self.event(format!(
                                    "ladder {} level={} stop: {}: {} ({})",
                                    w.as_str(),
                                    level,
                                    model.name(),
                                    e.message,
                                    trigger.as_str()
                                ));
                                return Err(e);
                            }
                            LadderAction::RetrySame if e.kind == LlmErrorKind::Transient && !retried => {
                                self.event(format!(
                                    "ladder {} level={} retry_same: {}: transient error, retrying once: {}",
                                    w.as_str(),
                                    level,
                                    model.name(),
                                    e.message
                                ));
                                retried = true;
                                Self::pause(self.backoff, cancel)?;
                            }
                            _ => {
                                self.event(format!(
                                    "ladder {} level={} {}: {}: giving up on this model: {}",
                                    w.as_str(),
                                    level,
                                    action.as_str(),
                                    model.name(),
                                    e.message
                                ));
                                last = e;
                                break;
                            }
                        }
                    }
                }
            }
        }
        Err(last)
    }

    fn final_chat(
        &self,
        w: Workload,
        req: &ChatRequest,
        cancel: Option<&CancelToken>,
        usage: &mut UsageTotals,
    ) -> Result<ChatResponse, LlmError> {
        let chain = self.chain_for(w)?;
        let model = &chain[0];
        let mut req = self.prepare(w, req);
        Self::check(cancel)?;
        let auxiliary = w == Workload::Compaction;
        let attempt = self.take_call(&mut req, true, auxiliary)?;
        self.notify(w, &req);
        let result = Self::attempt(model, &req, cancel, None, &self.workers);
        usage.record_attempt(&result);
        self.observe_attempt(w, &req, model, &result, auxiliary)?;
        drop(attempt);
        let response = result?;
        if is_empty_answer(&response) {
            return Err(LlmError::backend(format!("{} returned an empty answer", model.name()))
                .with_usage(Some(response.usage)));
        }
        Ok(self.record(w, model, response))
    }

    /// Streaming chat with the same retry / fallback / budget rules as
    /// [`Router::chat`], plus two streaming-specific ones:
    ///
    /// * once any text or tool call has been emitted, a failure is returned as
    ///   is — switching models then would print a second, different answer;
    /// * if the endpoint rejects the streaming request before sending anything
    ///   (`StreamRejected`), switch that model to buffered mode and replay its
    ///   answer as events. An explicit Retry-After may earn one buffered retry.
    pub fn chat_stream(&self, w: Workload, req: &ChatRequest, sink: &mut StreamSink<'_>) -> Result<ChatResponse, LlmError> {
        self.chat_stream_with(w, req, sink, None)
    }

    /// [`Router::chat_stream`] that stops as soon as `cancel` fires.
    pub fn chat_stream_with(
        &self,
        w: Workload,
        req: &ChatRequest,
        sink: &mut StreamSink<'_>,
        cancel: Option<&CancelToken>,
    ) -> Result<ChatResponse, LlmError> {
        let chain = self.chain_for(w)?;
        let auxiliary = w == Workload::Compaction;
        let mut req = self.prepare(w, req);
        let requested_cap = req.max_tokens;
        let mut notified = false;
        let mut last = LlmError::permanent("no attempt made");
        for (level, model) in chain.iter().enumerate() {
            let level = level + 1;
            let mut retried = false;
            let mut buffered = false;
            loop {
                Self::check(cancel)?;
                req.max_tokens = requested_cap;
                let _attempt = self.take_call(&mut req, false, auxiliary)?;
                if !notified {
                    self.notify(w, &req);
                    notified = true;
                }
                let mut emitted = false;
                let result = if buffered {
                    Self::attempt(model, &req, cancel, None, &self.workers)
                } else {
                    let mut wrapped = |e: StreamEvent| {
                        if e != StreamEvent::Done {
                            emitted = true;
                        }
                        sink(e)
                    };
                    Self::attempt(model, &req, cancel, Some(&mut wrapped), &self.workers)
                };
                self.observe_attempt(w, &req, model, &result, auxiliary)?;
                let err = match result {
                    Ok(r) if is_empty_answer(&r) && !buffered && !retried && !emitted && self.retry_empty_answer => {
                        retried = true;
                        self.event(format!(
                            "ladder {} level={} empty_answer: {} returned an empty answer, retrying once",
                            w.as_str(),
                            level,
                            model.name()
                        ));
                        continue;
                    }
                    Ok(r) if is_empty_answer(&r) => {
                        self.event(format!(
                            "ladder {} level={} empty_answer: {} returned an empty answer, stopping (BackendError)",
                            w.as_str(),
                            level,
                            model.name()
                        ));
                        return Err(LlmError::backend(format!("{} returned an empty answer", model.name())));
                    }
                    Ok(r) => {
                        if buffered {
                            emit_response(&r, sink);
                        }
                        return Ok(self.record(w, model, r));
                    }
                    Err(e) if e.is_cancelled() || e.is_truncated() => return Err(e),
                    Err(e) => e,
                };
                if emitted {
                    self.event(format!("{}: failed mid-stream, not switching models: {}", model.name(), err.message));
                    return Err(err);
                }
                if self.retry_provider_error(w, &err, retried, cancel)? {
                    retried = true;
                    continue;
                }
                if !buffered && err.kind == LlmErrorKind::StreamRejected {
                    self.event(format!("{}: streaming rejected ({}), retrying once buffered", model.name(), err.message));
                    buffered = true;
                    continue;
                }
                let trigger = classify_trigger(&err);
                let action = self.fallback.action_for(w, trigger);
                if action == LadderAction::Stop {
                    self.event(format!(
                        "ladder {} level={} stop: {}: {} ({})",
                        w.as_str(),
                        level,
                        model.name(),
                        err.message,
                        trigger.as_str()
                    ));
                    return Err(err);
                }
                if !buffered && err.kind == LlmErrorKind::Transient && !retried && action == LadderAction::RetrySame {
                    self.event(format!(
                        "ladder {} level={} retry_same: {}: transient error, retrying once: {}",
                        w.as_str(),
                        level,
                        model.name(),
                        err.message
                    ));
                    retried = true;
                    Self::pause(self.backoff, cancel)?;
                    continue;
                }
                self.event(format!(
                    "ladder {} level={} {}: {}: giving up on this model: {}",
                    w.as_str(),
                    level,
                    action.as_str(),
                    model.name(),
                    err.message
                ));
                last = err;
                break;
            }
        }
        Err(last)
    }

    fn event(&self, s: String) {
        self.events.lock().unwrap().push(s);
    }

    /// Fallback/retry events (for receipts and debugging).
    pub fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    /// Drain successful-call usage records (the CLI persists them).
    pub fn take_records(&self) -> Vec<UsageRecord> {
        std::mem::take(&mut *self.records.lock().unwrap())
    }

    /// All attempts and their known usage, independent of the successful
    /// records drained by the caller.
    pub fn totals(&self) -> UsageTotals {
        let usage = self.attempt_usage.lock().unwrap();
        UsageTotals {
            calls: self.call_budget.lock().unwrap().attempts,
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            cached_tokens: usage.cached_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        }
    }

    pub fn budget_exhausted(&self) -> bool {
        let budget = self.call_budget.lock().unwrap();
        budget.limit(self.max_calls).is_some_and(|max| budget.used >= max)
            || budget.remaining_output() == Some(0)
    }

    /// Remaining provider attempts across all workloads and turns.
    pub fn remaining_calls(&self) -> Option<u64> {
        let budget = self.call_budget.lock().unwrap();
        budget.limit(self.max_calls).map(|limit| limit.saturating_sub(budget.used))
    }

    /// Per-workload cache stats from successful calls only (see
    /// [`WorkloadCacheStats`]). The attempt totals are tracked separately.
    pub fn cache_stats(&self) -> BTreeMap<Workload, WorkloadCacheStats> {
        let recs = self.records.lock().unwrap();
        let mut map: BTreeMap<Workload, WorkloadCacheStats> = BTreeMap::new();
        for r in recs.iter() {
            let s = map.entry(r.workload).or_default();
            s.calls += 1;
            s.prompt_tokens += r.usage.prompt_tokens;
            s.cached_tokens += r.usage.cached_tokens;
            s.total_tokens += r.usage.prompt_tokens + r.usage.completion_tokens;
        }
        for s in map.values_mut() {
            s.hit_ratio = if s.prompt_tokens == 0 {
                0.0
            } else {
                s.cached_tokens as f64 / s.prompt_tokens as f64
            };
        }
        map
    }
}

#[cfg(test)]
#[path = "../tests/unit/router.rs"]
mod tests;
