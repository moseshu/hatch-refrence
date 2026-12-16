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

#[derive(Default)]
struct CallBudget {
    used: u64,
    final_call_guards: usize,
    output_limit: Option<u64>,
    output_used: u64,
    output_in_flight: u64,
    output_final_spent: bool,
    auxiliary: UsageTotals,
}

impl CallBudget {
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

pub struct Router {
    routes: HashMap<Workload, Vec<Arc<dyn ChatModel>>>,
    observers: Mutex<Vec<RequestObserver>>,
    exchange_observers: Mutex<Vec<ExchangeObserver>>,
    default_chain: Vec<Arc<dyn ChatModel>>,
    records: Mutex<Vec<UsageRecord>>,
    attempt_usage: Mutex<Usage>,
    events: Mutex<Vec<String>>,
    call_budget: Mutex<CallBudget>,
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

    pub fn wrapup_due(&self) -> bool {
        let budget = self.call_budget.lock().unwrap();
        let calls = self.max_calls.map(|max| max.saturating_sub(budget.used));
        calls != Some(0) && budget.remaining_output() != Some(0)
            && (calls == Some(1) || budget.output_wrapup_due())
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
    ) -> Result<(), LlmError> {
        let mut budget = self.call_budget.lock().unwrap();
        if let Some(max) = self.max_calls {
            if !budget.allows(max, final_call) {
                return Err(LlmError::budget(format!("call budget of {max} exhausted")));
            }
        }
        if let Some(left) = budget.remaining_output().filter(|_| !auxiliary) {
            let protected = budget.final_call_guards > 0 && !final_call;
            let reserve = if protected { budget.reserve() } else { 0 };
            let available = left.saturating_sub(budget.output_in_flight).saturating_sub(reserve);
            let cap = available.min(u64::from(req.max_tokens.unwrap_or(u32::MAX)));
            if cap == 0 || (final_call && self.max_calls.is_none() && !budget.output_wrapup_due()) {
                return Err(LlmError::budget("output token budget exhausted"));
            }
            if final_call && budget.output_wrapup_due() {
                budget.output_final_spent = true;
            }
            req.max_tokens = Some(cap as u32);
            budget.output_in_flight += cap;
        }
        budget.used += 1;
        Ok(())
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
    ) -> Result<ChatResponse, LlmError> {
        match (cancel, sink) {
            (Some(t), s) => crate::cancel::call(model, req, t, s),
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
            self.max_calls.is_none_or(|max| self.call_budget.lock().unwrap().allows(max, false))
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
                self.take_call(&mut req, false, auxiliary)?;
                if !notified {
                    self.notify(w, &req);
                    notified = true;
                }
                let result = Self::attempt(model, &req, cancel, None);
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
        self.take_call(&mut req, true, auxiliary)?;
        self.notify(w, &req);
        let result = Self::attempt(model, &req, cancel, None);
        usage.record_attempt(&result);
        self.observe_attempt(w, &req, model, &result, auxiliary)?;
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
                self.take_call(&mut req, false, auxiliary)?;
                if !notified {
                    self.notify(w, &req);
                    notified = true;
                }
                let mut emitted = false;
                let result = if buffered {
                    Self::attempt(model, &req, cancel, None)
                } else {
                    let mut wrapped = |e: StreamEvent| {
                        if e != StreamEvent::Done {
                            emitted = true;
                        }
                        sink(e)
                    };
                    Self::attempt(model, &req, cancel, Some(&mut wrapped))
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
            calls: self.call_budget.lock().unwrap().used,
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            cached_tokens: usage.cached_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        }
    }

    pub fn budget_exhausted(&self) -> bool {
        let budget = self.call_budget.lock().unwrap();
        self.max_calls.is_some_and(|max| budget.used >= max)
            || budget.remaining_output() == Some(0)
    }

    /// Remaining provider attempts across all workloads and turns.
    pub fn remaining_calls(&self) -> Option<u64> {
        self.max_calls
            .map(|limit| limit.saturating_sub(self.call_budget.lock().unwrap().used))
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
mod tests {
    use super::*;
    use crate::scripted::ScriptedModel;
    use crate::types::ChatMessage;

    fn req() -> ChatRequest {
        ChatRequest::new(vec![ChatMessage::user("hi")])
    }

    #[test]
    fn transient_retry_then_fallback() {
        let a = Arc::new(ScriptedModel::new("a", vec![
            Err(LlmError::transient("503")),
            Err(LlmError::transient("503")),
        ]));
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b")]));
        let r = Router::new(vec![a.clone(), b]).with_backoff(Duration::ZERO);
        let out = r.chat(Workload::Main, &req()).unwrap();
        assert_eq!(out.content.as_deref(), Some("from b"));
        assert_eq!(a.requests().len(), 2);
        assert_eq!(r.totals().calls, 3);
        assert_eq!(r.events().len(), 2);
    }

    #[test]
    fn observers_see_each_logical_request_once() {
        let a = Arc::new(ScriptedModel::new("a", vec![
            Err(LlmError::transient("503")),
            Err(LlmError::transient("503")),
            Err(LlmError::transient("503")),
            Err(LlmError::transient("503")),
        ]));
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b"), ChatResponse::text("again")]));
        let r = Router::new(vec![a, b]).with_backoff(Duration::ZERO);
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = seen.clone();
        r.observe_requests(Arc::new(move |_w: Workload, req: &ChatRequest| {
            log.lock().unwrap().push(req.messages[0].text_content());
        }));
        r.chat(Workload::Main, &req()).unwrap();
        let mut sink = |_e: StreamEvent| {};
        r.chat_stream(Workload::Main, &req(), &mut sink).unwrap();
        // One retry/fallback inside the first call: still one observation per call.
        assert_eq!(*seen.lock().unwrap(), vec!["hi".to_string(), "hi".to_string()]);
    }

    #[test]
    fn cancellation_is_never_retried_or_routed_to_a_fallback() {
        let a = Arc::new(ScriptedModel::ok("a", vec![ChatResponse::text("a")]));
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("b")]));
        let r = Router::new(vec![a.clone(), b.clone()]).with_backoff(Duration::ZERO);
        let t = CancelToken::new();
        t.cancel("Ctrl-C");
        let e = r.chat_with(Workload::Main, &req(), Some(&t)).unwrap_err();
        assert!(e.is_cancelled());
        let mut sink = |_e: StreamEvent| {};
        assert!(r.chat_stream_with(Workload::Main, &req(), &mut sink, Some(&t)).unwrap_err().is_cancelled());
        assert_eq!(a.requests().len() + b.requests().len(), 0);
        assert_eq!(r.totals().calls, 0);
        // A live token behaves like a plain call.
        let ok = r.chat_with(Workload::Main, &req(), Some(&CancelToken::new())).unwrap();
        assert_eq!(ok.content.as_deref(), Some("a"));
        assert!(matches!(hatch_core::Error::from(e), hatch_core::Error::Cancelled(_)));
    }

    #[test]
    fn permanent_error_skips_retry() {
        let a = Arc::new(ScriptedModel::new("a", vec![Err(LlmError::permanent("400"))]));
        let r = Router::single(a.clone());
        assert!(r.chat(Workload::Triage, &req()).is_err());
        assert_eq!(a.requests().len(), 1);
    }

    #[test]
    fn budget_stops_calls_and_default_max_tokens_applies() {
        let a = Arc::new(ScriptedModel::ok("a", vec![ChatResponse::text("1"), ChatResponse::text("2")]));
        let r = Router::single(a.clone()).with_max_calls(1).with_default_max_tokens(800);
        assert!(r.chat(Workload::Main, &req()).is_ok());
        let e = r.chat(Workload::Main, &req()).unwrap_err();
        assert!(e.is_budget());
        assert!(r.budget_exhausted());
        assert_eq!(a.requests()[0].max_tokens, Some(800));
        assert_eq!(r.totals().calls, 1);
    }

    #[test]
    fn output_budget_reprices_retries_and_streams_without_charging_reviews() {
        let mut response = ChatResponse::text("ok");
        response.usage.completion_tokens = 20;
        let model = Arc::new(ScriptedModel::new(
            "metered",
            vec![
                Ok(response.clone()),
                Ok(response.clone()),
                Err(LlmError::transient("retry").with_usage(Some(response.usage))),
                Ok(response.clone()),
                Ok(response),
            ],
        ));
        let router = Router::single(model.clone()).with_max_output_tokens(60);
        router.chat_review(&req(), &CancelToken::new()).unwrap();
        router.chat(Workload::Compaction, &req()).unwrap();
        assert_eq!(router.auxiliary_totals().completion_tokens, 40);
        assert_eq!(router.remaining_output_tokens(), Some(60));
        router.chat(Workload::Main, &req()).unwrap();
        router
            .chat_stream(Workload::Main, &req(), &mut |_| {})
            .unwrap();
        assert!(router.chat(Workload::Main, &req()).unwrap_err().is_budget());
        assert_eq!(router.totals().completion_tokens, 100);
        let caps: Vec<_> = model.requests().iter().map(|r| r.max_tokens).collect();
        assert_eq!(caps, [None, None, Some(60), Some(40), Some(20)]);
    }

    #[test]
    fn excess_provider_output_is_accounted_and_rejected() {
        let mut response = ChatResponse::text("over limit");
        response.usage.completion_tokens = 101;
        let model = Arc::new(ScriptedModel::ok("overrun", vec![response]));
        let router = Router::single(model).with_max_output_tokens(100);
        assert!(router.chat(Workload::Main, &req()).unwrap_err().is_budget());
        assert_eq!(router.totals().completion_tokens, 101);
        assert!(router.budget_exhausted());
    }

    #[test]
    fn concurrent_attempts_cannot_spend_the_same_output_allowance() {
        use std::sync::Barrier;
        let barrier = Arc::new(Barrier::new(2));
        let model_barrier = barrier.clone();
        let router = Router::single(Arc::new(crate::scripted::FnModel::new(
            "concurrent",
            move |r| {
                if r.max_tokens == Some(70) {
                    model_barrier.wait();
                    model_barrier.wait();
                }
                let mut response = ChatResponse::text("ok");
                response.usage.completion_tokens = u64::from(r.max_tokens.unwrap());
                Ok(response)
            },
        )))
        .with_max_output_tokens(100)
        .with_default_max_tokens(70);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| router.chat(Workload::Main, &req()));
            barrier.wait();
            let mut second = req();
            second.max_tokens = Some(60);
            let result = router.chat(Workload::Main, &second);
            barrier.wait();
            assert_eq!(result.unwrap().usage.completion_tokens, 30);
            assert_eq!(first.join().unwrap().unwrap().usage.completion_tokens, 70);
        });
        assert!(router.budget_exhausted());
    }

    #[test]
    fn missing_metering_charges_the_request_cap_and_zero_never_calls() {
        let model = Arc::new(ScriptedModel::ok(
            "unmetered",
            vec![ChatResponse::text("ok")],
        ));
        let zero = Router::single(model.clone()).with_max_output_tokens(0);
        assert!(zero.chat(Workload::Main, &req()).unwrap_err().is_budget());
        assert_eq!(zero.totals().calls, 0);
        let router = Router::single(model)
            .with_max_output_tokens(300)
            .with_default_max_tokens(90);
        router.chat(Workload::Main, &req()).unwrap();
        assert_eq!(router.remaining_output_tokens(), Some(210));
        router.restore_output_budget(300);
        assert_eq!(router.remaining_output_tokens(), Some(210));
    }

    #[test]
    fn overlapping_guards_protect_the_last_call_from_retries() {
        let a = Arc::new(ScriptedModel::new(
            "a",
            vec![
                Ok(ChatResponse::text("1")),
                Err(LlmError::transient("flaky")),
                Ok(ChatResponse::text("final")),
            ],
        ));
        let r = Router::single(a.clone()).with_max_calls(3);
        let first = r.protect_final_call();
        let last = r.protect_final_call();
        drop(first);
        assert!(r.chat(Workload::Main, &req()).is_ok());
        assert!(r.chat(Workload::Main, &req()).unwrap_err().is_budget());
        assert_eq!(a.requests().len(), 2);
        assert_eq!(r.remaining_calls(), Some(1));
        let out = last.chat(Workload::Main, &req(), None).unwrap();
        assert_eq!(out.content.as_deref(), Some("final"));
        assert!(r.budget_exhausted());
    }

    #[test]
    fn dropping_the_guard_releases_the_last_call() {
        let a = Arc::new(ScriptedModel::ok("a", vec![ChatResponse::text("ordinary")]));
        let r = Router::single(a).with_max_calls(1);
        {
            let _guard = r.protect_final_call();
            assert!(r.chat(Workload::Main, &req()).unwrap_err().is_budget());
        }
        let out = r.chat(Workload::Main, &req()).unwrap();
        assert_eq!(out.content.as_deref(), Some("ordinary"));
    }

    #[test]
    fn per_workload_routes() {
        let main = Arc::new(ScriptedModel::ok("main", vec![]));
        let cheap = Arc::new(ScriptedModel::ok("cheap", vec![ChatResponse::text("summary")]));
        let r = Router::new(vec![main]).route(Workload::Compaction, vec![cheap]);
        let out = r.chat(Workload::Compaction, &req()).unwrap();
        assert_eq!(out.content.as_deref(), Some("summary"));
        assert_eq!(r.take_records()[0].model, "scripted:cheap");
        assert_eq!(Workload::parse("memory_flush"), Some(Workload::MemoryFlush));
    }

    /// One scripted streaming attempt: events emitted, then the outcome.
    type StreamStep = Result<(Vec<StreamEvent>, ChatResponse), (Vec<StreamEvent>, LlmError)>;

    /// A model whose streaming path is scripted separately from its buffered path.
    struct StreamModel {
        stream: Mutex<Vec<StreamStep>>,
        buffered: Mutex<Vec<Result<ChatResponse, LlmError>>>,
    }

    impl ChatModel for StreamModel {
        fn name(&self) -> String {
            "stream-model".into()
        }
        fn chat(&self, _req: &ChatRequest) -> Result<ChatResponse, LlmError> {
            self.buffered.lock().unwrap().remove(0)
        }
        fn chat_stream(&self, _req: &ChatRequest, sink: &mut StreamSink<'_>) -> Result<ChatResponse, LlmError> {
            match self.stream.lock().unwrap().remove(0) {
                Ok((evs, r)) => {
                    evs.into_iter().for_each(&mut *sink);
                    Ok(r)
                }
                Err((evs, e)) => {
                    evs.into_iter().for_each(&mut *sink);
                    Err(e)
                }
            }
        }
    }

    fn collect(r: &Router, w: Workload) -> (Result<ChatResponse, LlmError>, Vec<StreamEvent>) {
        let mut evs = Vec::new();
        let out = r.chat_stream(w, &req(), &mut |e| evs.push(e));
        (out, evs)
    }

    #[test]
    fn stream_rejected_falls_back_to_buffered_once() {
        let m = Arc::new(StreamModel {
            stream: Mutex::new(vec![Err((vec![], LlmError::stream_rejected("HTTP 400")))]),
            buffered: Mutex::new(vec![Ok(ChatResponse::text("buffered"))]),
        });
        let r = Router::single(m);
        let (out, evs) = collect(&r, Workload::Main);
        assert_eq!(out.unwrap().content.as_deref(), Some("buffered"));
        assert_eq!(evs, vec![StreamEvent::TextDelta("buffered".into()), StreamEvent::Done]);
        assert_eq!(r.totals().calls, 2);
        assert!(r.events()[0].contains("retrying once buffered"));
    }

    #[test]
    fn stream_and_buffered_retry_both_count_reported_usage() {
        let m = Arc::new(StreamModel {
            stream: Mutex::new(vec![Err((vec![], LlmError::stream_rejected("rejected")
                .with_usage(Some(usage(100, 60, 10)))))]),
            buffered: Mutex::new(vec![Err(LlmError::permanent("output truncated")
                .with_usage(Some(usage(30, 3, 5))))]),
        });
        let r = Router::single(m);
        let (out, evs) = collect(&r, Workload::Main);
        assert!(out.is_err());
        assert!(evs.is_empty());
        assert_eq!(r.totals(), UsageTotals {
            calls: 2,
            prompt_tokens: 130,
            completion_tokens: 15,
            cached_tokens: 63,
            reasoning_tokens: 0,
        });
        assert!(r.take_records().is_empty());
    }

    #[test]
    fn no_model_switch_after_output_started() {
        let a = Arc::new(StreamModel {
            stream: Mutex::new(vec![Err((vec![StreamEvent::TextDelta("半".into())], LlmError::transient("reset")))]),
            buffered: Mutex::new(vec![]),
        });
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("other")]));
        let r = Router::new(vec![a, b.clone()]).with_backoff(Duration::ZERO);
        let (out, evs) = collect(&r, Workload::Main);
        assert!(out.is_err());
        assert_eq!(evs, vec![StreamEvent::TextDelta("半".into())]);
        assert!(b.requests().is_empty(), "fallback model must not run after partial output");
    }

    #[test]
    fn stream_errors_before_output_use_the_ladder_and_default_impl() {
        let a = Arc::new(StreamModel {
            stream: Mutex::new(vec![Err((vec![], LlmError::transient("503"))), Err((vec![], LlmError::transient("503")))]),
            buffered: Mutex::new(vec![]),
        });
        // ScriptedModel has no native streaming: the trait default replays its answer.
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b")]));
        let r = Router::new(vec![a, b]).with_backoff(Duration::ZERO).with_default_max_tokens(77);
        let (out, evs) = collect(&r, Workload::Main);
        assert_eq!(out.unwrap().content.as_deref(), Some("from b"));
        assert_eq!(evs.last(), Some(&StreamEvent::Done));
        assert_eq!(r.totals().calls, 3);
        assert_eq!(r.take_records()[0].model, "scripted:b");
    }

    fn usage(prompt: u64, cached: u64, completion: u64) -> Usage {
        Usage { prompt_tokens: prompt, cached_tokens: cached, completion_tokens: completion, reasoning_tokens: 0 }
    }

    #[test]
    fn cache_stats_aggregate_per_workload_from_observed_usage() {
        let a = Arc::new(ScriptedModel::ok("a", vec![
            ChatResponse { content: Some("x".into()), usage: usage(100, 60, 10), ..Default::default() },
            ChatResponse { content: Some("y".into()), usage: usage(200, 0, 5), ..Default::default() },
        ]));
        let r = Router::single(a).with_backoff(Duration::ZERO);
        r.chat(Workload::Main, &req()).unwrap();
        r.chat(Workload::Main, &req()).unwrap();
        let stats = r.cache_stats();
        let m = stats.get(&Workload::Main).unwrap();
        assert_eq!((m.calls, m.prompt_tokens, m.cached_tokens, m.total_tokens), (2, 300, 60, 315));
        assert!((m.hit_ratio - 0.2).abs() < 1e-9, "hit ratio is cached/prompt as reported");
        assert!(!stats.contains_key(&Workload::Brief), "workloads with no calls have no entry");
    }

    #[test]
    fn cache_ttl_is_applied_per_workload_and_never_overrides_the_request() {
        let a = Arc::new(ScriptedModel::ok("a", vec![ChatResponse::text("1"), ChatResponse::text("2")]));
        let r = Router::single(a.clone()).with_cache_ttl(Workload::Brief, 300).with_backoff(Duration::ZERO);
        r.chat(Workload::Brief, &req()).unwrap();
        assert_eq!(a.requests()[0].cache_ttl_secs, Some(300));
        r.chat(Workload::Main, &req()).unwrap();
        assert_eq!(a.requests()[1].cache_ttl_secs, None, "TTL is per workload");
        let mut explicit = req();
        explicit.cache_ttl_secs = Some(3600);
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("3")]));
        let r2 = Router::single(b.clone()).with_cache_ttl(Workload::Brief, 300);
        r2.chat(Workload::Brief, &explicit).unwrap();
        assert_eq!(b.requests()[0].cache_ttl_secs, Some(3600));
        assert_eq!(r.cache_ttl_for(Workload::Brief), Some(300));
    }

    #[test]
    fn ladder_refused_params_goes_to_next_model_without_retry() {
        let a = Arc::new(ScriptedModel::new("a", vec![Err(LlmError::permanent("400 bad request: unknown parameter"))]));
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b")]));
        let r = Router::new(vec![a.clone(), b]).with_backoff(Duration::ZERO);
        assert_eq!(r.chat(Workload::Main, &req()).unwrap().content.as_deref(), Some("from b"));
        assert_eq!(a.requests().len(), 1, "refused params must not be retried on the same model");
        assert!(r.events().iter().any(|e| e.contains("ladder main") && e.contains("next_model")));
    }

    #[test]
    fn ladder_timeout_retries_once_then_moves_on() {
        let a = Arc::new(ScriptedModel::new("a", vec![
            Err(LlmError::transient("request timeout")),
            Err(LlmError::transient("request timeout")),
        ]));
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b")]));
        let r = Router::new(vec![a.clone(), b]).with_backoff(Duration::ZERO);
        assert_eq!(r.chat(Workload::Main, &req()).unwrap().content.as_deref(), Some("from b"));
        assert_eq!(a.requests().len(), 2);
        assert_eq!(classify_trigger(&LlmError::transient("request timeout")), LadderTrigger::Timeout);
        assert_eq!(classify_trigger(&LlmError::transient("HTTP 503")), LadderTrigger::ServerError);
        assert_eq!(classify_trigger(&LlmError::permanent("400")), LadderTrigger::RefusedParams);
    }

    #[test]
    fn provider_directives_do_not_advance_the_model_chain() {
        // The kind decides the rung even when the body text looks like a 5xx.
        let limited = |seconds| LlmError::rate_limited(Duration::from_secs(seconds), "HTTP 503 upstream busy");
        let overflow = LlmError::context_overflow("HTTP 400: maximum context length is 8192 tokens");
        assert_eq!(classify_trigger(&limited(1)), LadderTrigger::Timeout);
        assert_eq!(classify_trigger(&overflow), LadderTrigger::RefusedParams);

        for (error, action, attempts) in [
            (limited(0), LadderAction::RetrySame, 2),
            (limited(120), LadderAction::RetrySame, 1),
            (limited(1), LadderAction::NextModel, 1),
            (limited(1), LadderAction::Stop, 1),
            (overflow, LadderAction::NextModel, 1),
        ] {
            let trigger = classify_trigger(&error);
            let table = FallbackTable::default().with_rules(
                Workload::Main,
                vec![FallbackRule { trigger, action }],
            );
            let a = Arc::new(ScriptedModel::new("a", vec![Err(error.clone()); attempts]));
            let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b")]));
            let router = Router::new(vec![a.clone(), b.clone()])
                .with_backoff(Duration::ZERO)
                .with_fallback_table(table);
            assert_eq!(router.chat(Workload::Main, &req()).unwrap_err(), error);
            assert_eq!(a.requests().len(), attempts);
            assert!(b.requests().is_empty());
        }
    }

    #[test]
    fn ladder_empty_answer_stops_with_backend_error_and_records_nothing() {
        // Two empties: the first earns one blind retry, the second stops.
        let a = Arc::new(ScriptedModel::ok("a", vec![ChatResponse::text("   "), ChatResponse::text("")]));
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b")]));
        let r = Router::new(vec![a.clone(), b.clone()]).with_backoff(Duration::ZERO);
        let e = r.chat(Workload::Main, &req()).unwrap_err();
        assert_eq!(e.kind, LlmErrorKind::Backend);
        assert_eq!(a.requests().len(), 2, "empty answer retries exactly once");
        assert!(b.requests().is_empty(), "empty answer must not fall through to the next model");
        assert!(r.take_records().is_empty(), "empty answers record no usage");
        assert!(r.events().iter().any(|e| e.contains("empty_answer") && e.contains("BackendError")));
    }

    #[test]
    fn ladder_empty_answer_retry_recovers() {
        let a = Arc::new(ScriptedModel::ok("a", vec![ChatResponse::text(""), ChatResponse::text("recovered")]));
        let r = Router::new(vec![a.clone()]).with_backoff(Duration::ZERO);
        assert_eq!(r.chat(Workload::Main, &req()).unwrap().content.as_deref(), Some("recovered"));
        assert_eq!(a.requests().len(), 2);
    }

    #[test]
    fn ladder_stop_action_is_honoured_for_server_errors() {
        let table = FallbackTable::new(
            [(Workload::Main, vec![FallbackRule { trigger: LadderTrigger::ServerError, action: LadderAction::Stop }])]
                .into_iter()
                .collect(),
        );
        let a = Arc::new(ScriptedModel::new("a", vec![Err(LlmError::transient("HTTP 503"))]));
        let b = Arc::new(ScriptedModel::ok("b", vec![ChatResponse::text("from b")]));
        let r = Router::new(vec![a.clone(), b.clone()]).with_backoff(Duration::ZERO).with_fallback_table(table);
        assert!(r.chat(Workload::Main, &req()).is_err());
        assert!(b.requests().is_empty(), "stop action must not try the next model");
        assert!(r.events().iter().any(|e| e.contains("level=1 stop")));
    }

    #[test]
    fn context_window_comes_from_the_first_model_in_the_chain() {
        // §3.4: the window of the model that will actually run the turn.
        let declared =
            Arc::new(ScriptedModel::ok("a", vec![]).with_context_window(Some(32_000)));
        let silent = Arc::new(ScriptedModel::ok("b", vec![]));
        let r = Router::new(vec![declared.clone(), silent.clone()]);
        assert_eq!(r.context_window(Workload::Main), Some(32_000));
        let r = Router::new(vec![silent.clone(), declared.clone()]);
        assert_eq!(r.context_window(Workload::Main), None, "a silent first model means unknown");
        let r = Router::single(silent);
        assert_eq!(r.context_window(Workload::Main), None);
    }
}
