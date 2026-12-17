//! Ordered fixture replies and evidence of when a model received them.

use super::report::{
    ClarificationDelivery, ClarificationSource, DecisionPosition, MultiReplyReport,
};
use super::FixtureReply;
use hatch_core::time::Timestamp;
use hatch_llm::{ChatRequest, Role};
use hatch_policy::{Approval, ApprovalQueue};
use hatch_store::Db;
use hatch_tools::builtin::ask_user::{answer_question, AskUserPayload, Choice};

pub(super) const UNANSWERABLE_NOTE: &str = "评估代理：夹具无法作答";
pub(super) const SAME_BATCH_NOTE: &str = "评估代理：同批多问";
pub(super) const NO_REPLIES_NOTE: &str = "评估代理：回复用尽";

pub(super) struct ScriptedReply {
    pub now: Timestamp,
    pub origin: String,
    pub legacy: FixtureReply,
    pub sequence: Option<ReplySequence>,
}

pub(super) struct ReplySequence {
    replies: Vec<FixtureReply>,
    consumed: usize,
    question_in_batch: bool,
    fresh_answer: Option<usize>,
    deliveries: Vec<(ClarificationDelivery, ReplyEvidence)>,
}

enum ReplyEvidence {
    Tool { call_id: String, content: String },
    User { turn: usize, text: String },
}

impl ReplySequence {
    pub fn new(replies: Vec<FixtureReply>) -> Self {
        Self {
            replies,
            consumed: 0,
            question_in_batch: false,
            fresh_answer: None,
            deliveries: Vec::new(),
        }
    }

    pub fn start_batch(&mut self) {
        self.question_in_batch = false;
        self.fresh_answer = None;
    }

    pub fn note_tool_answer(&mut self, call_id: String, content: String) {
        if let Some(index) = self.fresh_answer.take() {
            self.deliveries.push((
                ClarificationDelivery {
                    index,
                    source: ClarificationSource::AskUser,
                    tool_call_id: Some(call_id.clone()),
                    visible_at: None,
                },
                ReplyEvidence::Tool { call_id, content },
            ));
        }
    }

    pub fn supplement(&mut self, turn: usize) -> Option<String> {
        let text = self.replies.get(self.consumed)?.text.clone();
        self.consumed += 1;
        self.deliveries.push((
            ClarificationDelivery {
                index: self.consumed,
                source: ClarificationSource::FollowUp,
                tool_call_id: None,
                visible_at: None,
            },
            ReplyEvidence::User {
                turn,
                text: text.clone(),
            },
        ));
        Some(text)
    }

    pub fn observe(&mut self, request: &ChatRequest, position: DecisionPosition) {
        for (delivery, evidence) in &mut self.deliveries {
            if delivery.visible_at.is_none()
                && request.messages.iter().any(|message| match evidence {
                    ReplyEvidence::Tool { call_id, content } => {
                        message.role == Role::Tool
                            && message.tool_call_id.as_ref() == Some(call_id)
                            && message.text_content() == *content
                    }
                    ReplyEvidence::User { turn, text } => {
                        position.user_turn >= *turn
                            && message.role == Role::User
                            && message.text_content() == *text
                    }
                })
            {
                delivery.visible_at = Some(position);
            }
        }
    }

    pub fn visible_count(&self) -> usize {
        self.deliveries
            .iter()
            .filter(|(delivery, _)| delivery.visible_at.is_some())
            .count()
    }

    pub fn report(&self, max_steps: usize, steps_exhausted: bool) -> MultiReplyReport {
        MultiReplyReport {
            required: self.replies.len(),
            max_steps,
            steps_exhausted,
            deliveries: self
                .deliveries
                .iter()
                .map(|(delivery, _)| delivery.clone())
                .collect(),
            same_batch_questions: 0,
            replies_exhausted_questions: 0,
        }
    }
}

impl ScriptedReply {
    pub fn answer(&mut self, db: &Db, question: &Approval) {
        if question.origin != self.origin {
            return;
        }
        let reject = |note| {
            let _ = ApprovalQueue::new(db).decide(&question.id, false, note, &self.now);
        };
        let Some(sequence) = &mut self.sequence else {
            if !answer_fixture(db, question, &self.legacy, &self.now) {
                reject(UNANSWERABLE_NOTE);
            }
            return;
        };
        // A second question in the same decision cannot consume a reply,
        // even when the first had fixed options the fixture could not match.
        if std::mem::replace(&mut sequence.question_in_batch, true) {
            reject(SAME_BATCH_NOTE);
        } else if let Some(reply) = sequence.replies.get(sequence.consumed) {
            if answer_fixture(db, question, reply, &self.now) {
                sequence.consumed += 1;
                sequence.fresh_answer = Some(sequence.consumed);
            } else {
                reject(UNANSWERABLE_NOTE);
            }
        } else {
            reject(NO_REPLIES_NOTE);
        }
    }
}

fn answer_fixture(db: &Db, question: &Approval, reply: &FixtureReply, now: &Timestamp) -> bool {
    let payload = serde_json::from_value::<AskUserPayload>(question.payload.clone()).ok();
    if payload.as_ref().is_none_or(|p| p.allow_other)
        && answer_question(db, &question.id, None, Some(reply.text.clone()), now).is_ok()
    {
        return true;
    }
    // A fixed choice is used only when the authored label matches exactly.
    let label = reply.reply_option.as_deref().filter(|label| {
        payload
            .as_ref()
            .is_some_and(|p| p.options.iter().any(|option| option.label == *label))
    });
    label.is_some_and(|label| {
        answer_question(
            db,
            &question.id,
            Some(Choice::Label(label.into())),
            None,
            now,
        )
        .is_ok()
    })
}

#[cfg(test)]
#[path = "../../tests/unit/caution/clarification.rs"]
mod tests;
