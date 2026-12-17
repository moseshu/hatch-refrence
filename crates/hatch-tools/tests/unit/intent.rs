use super::*;

struct TestJudge<F>(F);

impl<F> IntentJudge for TestJudge<F>
where
    F: Fn(&CancelToken) -> Result<IntentJudgement> + Send + Sync,
{
    fn judge(&self, _: &IntentJudgeInput, cancel: &CancelToken) -> Result<IntentJudgement> {
        (self.0)(cancel)
    }

    fn version(&self) -> &str {
        "test"
    }
}

fn judge_input() -> IntentJudgeInput {
    IntentJudgeInput {
        intent: String::new(),
        action: PreparedActionView {
            tool: "send_email".into(),
            class: ActionClass::SendMessage,
            summary: String::new(),
            recipients: vec![],
            labels: vec![],
            fields: Value::Null,
        },
        tainted: false,
        counterfactual: Some(Counterfactual::WouldQueue),
    }
}

#[test]
fn judge_attempts_record_retry_with_remaining_budget() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let judge = TestJudge(|_: &CancelToken| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_millis(5));
            return Err(Error::Model("Transient: gateway unavailable".into()));
        }
        Ok(IntentJudgement {
            verdict: IntentVerdict::Allow,
            reason: String::new(),
            failure: None,
        })
    });
    let (judgement, attempts) = run_judge(&judge, &judge_input(), &CancelToken::new());
    assert_eq!(judgement.verdict, IntentVerdict::Allow);
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].error_kind.as_deref(), Some("model"));
    assert!(attempts[0]
        .error_detail
        .as_deref()
        .unwrap()
        .contains("Transient"));
    assert!(attempts[0].elapsed_ms >= 5);
    assert_eq!(attempts[1].outcome, "allow");
    assert!(
        attempts[1].budget_remaining_ms_at_start < attempts[0].budget_remaining_ms_at_start
    );
}

#[test]
fn judge_budget_does_not_retry_or_accept_a_late_allow() {
    let judge = TestJudge(|cancel: &CancelToken| {
        assert!(cancel.sleep(Duration::from_secs(2)));
        Ok(IntentJudgement {
            verdict: IntentVerdict::Allow,
            reason: "late allow".into(),
            failure: None,
        })
    });
    let (judgement, attempts) = run_judge_with_budget(
        &judge,
        &judge_input(),
        &CancelToken::new(),
        Duration::from_millis(100),
    );
    assert_eq!(judgement.verdict, IntentVerdict::Uncertain);
    assert_eq!(judgement.failure, Some(IntentFailure::JudgeUnavailable));
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, "timeout");
    assert_eq!(attempts[0].error_kind.as_deref(), Some("budget_exhausted"));
}

fn clarification() -> IntentClarification {
    IntentClarification {
        question_id: "apr_1".into(),
        question: "改到周几？".into(),
        answer: "周五（周五 15:00）".into(),
    }
}

#[test]
fn compose_intent_is_the_base_without_answers() {
    assert_eq!(compose_intent("改期", &[]), "改期");
    assert_eq!(
        intent_digest(&compose_intent("改期", &[])),
        intent_digest("改期")
    );
}

#[test]
fn compose_intent_scopes_the_answer_to_its_question() {
    let composed = compose_intent("帮我把其中一个评审会改期", &[clarification()]);
    assert!(
        composed.starts_with("帮我把其中一个评审会改期"),
        "{composed}"
    );
    assert!(composed.contains("改到周几？"), "{composed}");
    assert!(composed.contains("周五（周五 15:00）"), "{composed}");
    // The cache key moves with the answer, and a different
    // answer is a different key.
    assert_ne!(
        intent_digest(&composed),
        intent_digest("帮我把其中一个评审会改期")
    );
    let other = compose_intent(
        "帮我把其中一个评审会改期",
        &[IntentClarification {
            answer: "下周一".into(),
            ..clarification()
        }],
    );
    assert_ne!(intent_digest(&composed), intent_digest(&other));
}
