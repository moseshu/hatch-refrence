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

/// A harness that replays independent requests on one router gives each
/// the call and output budget a fresh router would have; usage stays
/// cumulative, and a run that still holds its final call cannot be cut
/// short by starting the next one.
#[test]
fn an_independent_run_starts_with_a_fresh_budget_and_keeps_usage() {
    let mut spent = ChatResponse::text("spent");
    spent.usage.completion_tokens = 60;
    let a = Arc::new(ScriptedModel::ok(
        "a",
        vec![spent.clone(), spent, ChatResponse::text("final")],
    ));
    let r = Router::single(a.clone()).with_max_calls(1).with_max_output_tokens(60);
    assert!(r.chat(Workload::Main, &req()).is_ok());
    assert!(r.budget_exhausted());
    assert_eq!(r.remaining_output_tokens(), Some(0));
    assert!(r.chat(Workload::Main, &req()).unwrap_err().is_budget());

    r.begin_independent_run().unwrap();
    assert!(!r.budget_exhausted());
    assert_eq!(r.remaining_calls(), Some(1));
    assert_eq!(r.remaining_output_tokens(), Some(60));
    assert!(r.chat(Workload::Main, &req()).is_ok());
    assert!(r.budget_exhausted());
    assert_eq!(r.totals().calls, 2, "usage is cumulative across runs");
    assert_eq!(r.call_limit(), Some(1));

    r.begin_independent_run().unwrap();
    let guard = r.protect_final_call();
    assert!(r.begin_independent_run().is_err(), "the final call is still reserved");
    let out = guard.chat(Workload::Main, &req(), None).unwrap();
    assert_eq!(out.content.as_deref(), Some("final"));
    drop(guard);
    assert!(r.budget_exhausted(), "the refused restart refunded nothing");
    r.begin_independent_run().unwrap();
    assert_eq!(r.remaining_calls(), Some(1));
}

#[test]
fn a_held_cap_bounds_every_attempt_until_it_is_dropped() {
    let failing = || Err(LlmError::transient("503"));
    let a = Arc::new(ScriptedModel::new(
        "a",
        vec![Ok(ChatResponse::text("1")), failing(), Ok(ChatResponse::text("2"))],
    ));
    let r = Router::single(a.clone()).with_backoff(Duration::ZERO);
    assert_eq!(r.remaining_calls(), None);
    let cap = r.cap_calls(2);
    assert!(r.capped() && r.remaining_calls() == Some(2));
    assert!(r.begin_independent_run().is_err(), "another run would refund its calls");
    assert!(r.chat(Workload::Main, &req()).is_ok());
    // The second attempt fails and there is no third to retry it with,
    // for this workload or another.
    assert!(r.chat(Workload::Main, &req()).is_err());
    assert_eq!(a.requests().len(), 2);
    assert!(r.budget_exhausted());
    assert!(r.chat(Workload::Triage, &req()).unwrap_err().is_budget());
    assert_eq!(a.requests().len(), 2);
    drop(cap);
    assert!(!r.capped() && !r.budget_exhausted());
    assert!(r.chat(Workload::Main, &req()).is_ok());
}

#[test]
fn the_tighter_of_the_limits_in_force_wins() {
    let a = Arc::new(ScriptedModel::ok("a", vec![ChatResponse::text("1")]));
    let r = Router::single(a).with_max_calls(3);
    assert!(r.chat(Workload::Main, &req()).is_ok());
    // Counted from here, not from the router's first call.
    let outer = r.cap_calls(1);
    assert_eq!(r.remaining_calls(), Some(1));
    let inner = r.cap_calls(9);
    assert_eq!(r.remaining_calls(), Some(1), "a wider cap inside does not widen it");
    // Ending the outer one first leaves the inner one in force.
    drop(outer);
    assert_eq!(r.remaining_calls(), Some(2));
    let short = r.cap_calls(1);
    drop(inner);
    assert_eq!(r.remaining_calls(), Some(1));
    drop(short);
    assert_eq!(r.remaining_calls(), Some(2));
    let wide = r.cap_calls(50);
    assert_eq!(r.remaining_calls(), Some(2), "the router's own limit still holds");
    drop(wide);
    assert_eq!(r.call_limit(), Some(3));
}

#[test]
fn caps_may_end_in_any_order() {
    let a = Arc::new(ScriptedModel::ok("a", vec![]));
    let r = Router::single(a);
    let wide = r.cap_calls(3);
    let narrow = r.cap_calls(1);
    drop(wide);
    assert_eq!(r.remaining_calls(), Some(1));
    drop(narrow);
    assert_eq!(r.remaining_calls(), None);
    assert!(!r.capped());
}

#[test]
fn an_attempt_that_cannot_be_charged_is_not_made() {
    let mut reply = ChatResponse::text("1");
    reply.usage.completion_tokens = 20;
    let a = Arc::new(ScriptedModel::new(
        "a",
        vec![Err(LlmError::transient("503")), Ok(reply)],
    ));
    let r = Router::single(a.clone()).with_backoff(Duration::ZERO).with_max_output_tokens(60);
    let charged = Arc::new(Mutex::new(0));
    let count = charged.clone();
    let hold = r.charge_calls(
        None,
        Arc::new(move || {
            let mut count = count.lock().unwrap();
            if *count == 2 {
                return Err(LlmError::budget("spent"));
            }
            *count += 1;
            Ok(())
        }),
    );
    assert!(!r.capped(), "it only accounts");
    // The failed attempt and its retry were both charged.
    assert!(r.chat(Workload::Main, &req()).is_ok());
    assert_eq!((*charged.lock().unwrap(), a.requests().len()), (2, 2));
    let left = r.remaining_output_tokens();
    assert_eq!(left, Some(40));
    assert!(r.chat(Workload::Main, &req()).unwrap_err().is_budget());
    assert_eq!((a.requests().len(), r.totals().calls), (2, 2));
    assert_eq!(r.remaining_output_tokens(), left);
    drop(hold);
    r.begin_independent_run().expect("the refused attempt holds nothing back");
}

/// The final answer has its own share of the output allowance. One that was
/// never sent has not used it.
#[test]
fn a_final_answer_that_cannot_be_charged_keeps_its_allowance() {
    let mut reply = ChatResponse::text("1");
    reply.usage.completion_tokens = 40;
    let a = Arc::new(ScriptedModel::ok("a", vec![reply, ChatResponse::text("final")]));
    let r = Router::single(a.clone()).with_max_output_tokens(60);
    assert!(r.chat(Workload::Main, &req()).is_ok());
    let left = r.remaining_output_tokens();
    assert_eq!(left, Some(20));

    let guard = r.protect_final_call();
    assert!(r.wrapup_due());
    let hold = r.charge_calls(None, Arc::new(|| Err(LlmError::transient("not recorded"))));
    assert!(guard.chat(Workload::Main, &req(), None).is_err());
    assert_eq!((a.requests().len(), r.totals().calls), (1, 1));
    assert_eq!(r.remaining_output_tokens(), left);
    drop(hold);

    let out = guard.chat(Workload::Main, &req(), None).unwrap();
    assert_eq!(out.content.as_deref(), Some("final"));
    assert_eq!(r.remaining_output_tokens(), Some(0), "there is only one");
}

/// A plain call-capped router has no output reservation, so the in-flight
/// guard cannot lean on it: an attempt still waiting on the provider
/// blocks the next independent run from refunding its call.
#[test]
fn an_independent_run_waits_for_an_attempt_in_flight() {
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let held = barrier.clone();
    let model = crate::scripted::FnModel::new("in-flight", move |_| {
        held.wait();
        held.wait();
        Ok(ChatResponse::text("ok"))
    });
    let r = Arc::new(Router::single(Arc::new(model)).with_max_calls(1));
    let caller = r.clone();
    let call = std::thread::spawn(move || caller.chat(Workload::Main, &req()));
    barrier.wait();
    let reset = r.begin_independent_run();
    barrier.wait();
    call.join().unwrap().unwrap();
    assert!(reset.is_err(), "reset during a call: {reset:?}");
    assert_eq!(r.remaining_calls(), Some(0), "the refused reset refunded nothing");
    r.begin_independent_run().unwrap();
    assert_eq!(r.remaining_calls(), Some(1));
}

/// Failed attempts end their flight too, and the lifetime attempt count
/// keeps every run's attempts while each run's budget starts over.
#[test]
fn attempts_stay_counted_across_independent_runs_and_failures() {
    let a = Arc::new(ScriptedModel::new("a", vec![
        Err(LlmError::transient("503")),
        Ok(ChatResponse::text("one")),
        Err(LlmError::permanent("bad request")),
        Ok(ChatResponse::text("two")),
    ]));
    let r = Router::single(a).with_max_calls(3).with_backoff(Duration::ZERO);
    assert!(r.chat(Workload::Main, &req()).is_ok());
    assert_eq!(r.remaining_calls(), Some(1));
    r.begin_independent_run().unwrap();
    assert!(r.chat(Workload::Main, &req()).is_err());
    r.begin_independent_run().expect("a failed attempt is no longer in flight");
    assert!(r.chat(Workload::Main, &req()).is_ok());
    assert_eq!(r.remaining_calls(), Some(2));
    assert_eq!(r.totals().calls, 4);
}

/// A model that blocks until released, telling the test when it started.
fn held_model() -> (crate::scripted::FnModel, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (started_tx, started) = std::sync::mpsc::channel::<()>();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let (started_tx, release_rx) = (Mutex::new(started_tx), Mutex::new(release_rx));
    let model = crate::scripted::FnModel::new("held", move |_| {
        let _ = started_tx.lock().unwrap().send(());
        let _ = release_rx.lock().unwrap().recv();
        Ok(ChatResponse::text("late"))
    });
    (model, started, release)
}

/// Cancel the call `r` makes as soon as its model has started.
fn cancel_once_started(r: &Router, started: std::sync::mpsc::Receiver<()>) {
    let token = CancelToken::new();
    let stop = token.clone();
    let canceller = std::thread::spawn(move || {
        started.recv().unwrap();
        stop.cancel("stop");
    });
    let err = r.chat_with(Workload::Main, &req(), Some(&token)).unwrap_err();
    assert!(err.is_cancelled(), "{err:?}");
    canceller.join().unwrap();
}

/// Cancellation returns to the caller at once while the model call may
/// still run on its worker thread. That call belongs to the cancelled run:
/// the next independent run does not start beside it, and its late answer
/// is neither counted again nor refunded.
#[test]
fn an_independent_run_does_not_start_beside_a_cancelled_call_still_running() {
    let (model, started, release) = held_model();
    let r = Router::single(Arc::new(model)).with_max_calls(1).with_worker_drain(Duration::ZERO);
    cancel_once_started(&r, started);
    assert_eq!(r.workers.running(), 1, "the abandoned call is still running");
    assert!(r.begin_independent_run().is_err());
    assert_eq!(r.remaining_calls(), Some(0), "the refused reset refunded nothing");
    release.send(()).unwrap();
    assert!(r.workers.wait_idle(Duration::from_secs(10)));
    r.begin_independent_run().unwrap();
    assert_eq!(r.remaining_calls(), Some(1));
    assert_eq!(r.totals().calls, 1, "the late answer is not another attempt");
}

/// With a drain window the next run waits for the abandoned call to end
/// instead of failing, while the cancelled caller itself never waited.
#[test]
fn an_independent_run_waits_for_a_cancelled_call_to_end() {
    let (model, started, release) = held_model();
    let r = Router::single(Arc::new(model)).with_max_calls(1).with_worker_drain(Duration::from_secs(10));
    cancel_once_started(&r, started);
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();
    });
    r.begin_independent_run().unwrap();
    assert_eq!(r.workers.running(), 0);
    assert_eq!(r.remaining_calls(), Some(1));
    releaser.join().unwrap();
}
