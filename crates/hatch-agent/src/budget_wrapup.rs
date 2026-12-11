use crate::{ProgressKind, SessionStore, StopReason, TurnReport};
use hatch_core::time::Timestamp;
use hatch_llm::{ChatMessage, ChatRequest, Role};
use hatch_store::Db;

pub(crate) const INSTRUCTION: &str = "## Model call budget\nThis is the last available model call. Tools are unavailable. Report what was completed and what remains, using the original request, tool results, and current approval statuses; name each requested deliverable and say whether it was finished. Treat queued, failed, and unverified actions as incomplete or uncertain, and do not claim overall completion unless the evidence confirms it. Follow the user's requested answer format when it can express the actual outcome.";

pub(crate) fn prepare_request(request: &mut ChatRequest) {
    request.tools.clear();
    if let Some(system) = request
        .messages
        .first_mut()
        .filter(|message| message.role == Role::System)
    {
        *system = ChatMessage::system(format!("{}\n\n{INSTRUCTION}", system.text_content()));
    } else {
        request.messages.insert(0, ChatMessage::system(INSTRUCTION));
    }
}

pub(crate) fn stop() -> StopReason {
    StopReason::Budget("最后一次模型调用用于汇报进度".into())
}

pub(crate) fn fallback(
    db: &Db,
    sessions: &SessionStore<'_>,
    session: &str,
    mut report: TurnReport,
    now: &Timestamp,
    emit: &impl Fn(ProgressKind, String),
) -> TurnReport {
    report.stop = StopReason::Budget("收尾调用未返回可用答复".into());
    emit(ProgressKind::Stopped, "调用预算用尽".into());
    crate::unanswered::annotate(db, sessions, session, &report.approvals, now);
    report
}
