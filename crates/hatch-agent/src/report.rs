//! How a turn ended, and the receipt shown when it did not end in an answer.

use crate::reanchor::PlanTurnReport;
use crate::system_prompt::LayerTokens;
use hatch_llm::Usage;

#[derive(Clone, Debug, PartialEq)]
pub enum StopReason {
    Answered,
    /// Candidate completion rejected by independent evidence or pending effects.
    VerificationBlocked(String),
    /// The task failed, and independent verification confirmed the
    /// delivered answer (`TurnReport::answer`) as an accurate,
    /// evidence-backed report of that failure. Never a success. Holds the
    /// grader's failure summary.
    VerifiedFailure(String),
    StepLimit,
    AwaitingApproval,
    CallReserve,
    Budget(String),
    /// The model used its output allowance before finishing its response.
    Truncated(String),
    ModelError(String),
    /// Stopped on request (Ctrl-C, parent cancelled). A third terminal state:
    /// not a failure, not "ran out of steps". Effects already applied stay.
    Cancelled(String),
    /// D2: the turn drifted off its bound plan (N consecutive off-plan
    /// calls, or one off-plan state-changing call). The plan was flagged
    /// `needs_reapproval`; the turn stopped instead of running on.
    PlanDeviation(String),
}

#[derive(Clone, Debug)]
pub struct TurnReport {
    pub answer: Option<String>,
    /// What the model wrote, when `answer` is the notice of actions still
    /// awaiting approval instead. Set only if nothing else is left to
    /// verify, for a caller that delivers a text of its own (a report).
    /// The model may claim in it that such an action was done: whoever
    /// delivers it must say that it was not.
    pub withheld: Option<String>,
    pub verification: Vec<hatch_plan::verification::VerificationReport>,
    pub stop: StopReason,
    pub steps: usize,
    pub tool_calls: Vec<String>,
    pub approvals: Vec<String>,
    pub compacted: bool,
    /// A background compaction job was requested for this session. The
    /// turn itself ran with the full history; the summary lands next turn.
    pub compaction_requested: bool,
    /// Provider attempts in the main loop, plus turn-end grader requests.
    pub model_calls: u64,
    pub usage: Usage,
    /// Per-layer estimated token counts of the last assembled context
    /// of this turn (spec, memory, skills, summary, history, ...).
    /// ESTIMATES from the local `chars / 4` heuristic, not provider
    /// usage: see [`LayerTokens`]. All zero when the turn never
    /// assembled a context (cancelled before the first step).
    pub layers: LayerTokens,
    /// The context contained untrusted content when the turn ended.
    pub tainted: bool,
    /// Sub-agent runs started in this turn.
    pub subagents: Vec<String>,
    /// D2: what this turn did against its bound plan (None when the turn
    /// was unbound). Carries even when the turn answered normally.
    pub plan: Option<PlanTurnReport>,
    /// Every call this turn, in order, with what it came to: the record
    /// the plan check reads (the reported tool, its arguments, the class
    /// dispatch acted on, the stage it reached and the approval it went
    /// through), for evaluations that judge a trajectory the same way.
    /// A stage is as of the call; an approval decided later is not
    /// reflected here.
    pub calls: Vec<crate::reanchor::CallRef>,
}

impl Default for TurnReport {
    fn default() -> Self {
        TurnReport {
            answer: None,
            withheld: None,
            verification: Vec::new(),
            stop: StopReason::StepLimit,
            steps: 0,
            tool_calls: vec![],
            approvals: vec![],
            compacted: false,
            compaction_requested: false,
            model_calls: 0,
            usage: Usage::default(),
            layers: LayerTokens::default(),
            tainted: false,
            subagents: vec![],
            plan: None,
            calls: vec![],
        }
    }
}

pub(crate) fn add_usage(total: &mut Usage, u: &Usage) {
    total.prompt_tokens += u.prompt_tokens;
    total.completion_tokens += u.completion_tokens;
    total.cached_tokens += u.cached_tokens;
    total.reasoning_tokens += u.reasoning_tokens;
}

impl TurnReport {
    pub fn is_cancelled(&self) -> bool {
        matches!(self.stop, StopReason::Cancelled(_))
    }

    /// One-line summary of what was done so far (used in receipts and handoffs).
    pub fn done_summary(&self) -> String {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for t in &self.tool_calls {
            match counts.iter_mut().find(|(n, _)| n == t) {
                Some((_, c)) => *c += 1,
                None => counts.push((t.clone(), 1)),
            }
        }
        if counts.is_empty() {
            return "还没有调用任何工具".into();
        }
        let list: Vec<String> = counts.iter().map(|(n, c)| format!("{n}×{c}")).collect();
        format!("调用了 {}", list.join("、"))
    }

    /// What happened in a turn that did not reach an answer — never pretend
    /// the task is done.
    pub fn receipt(&self) -> String {
        let why = match &self.stop {
            StopReason::Answered => return "已回答。".into(),
            StopReason::VerificationBlocked(m) => return format!("（{m}）"),
            StopReason::VerifiedFailure(m) => format!("独立核验确认任务未达成（{m}）"),
            StopReason::StepLimit => format!("达到单轮步数上限（{} 步），任务没有完成", self.steps),
            StopReason::AwaitingApproval => "已提交审批，等待结果后继续".into(),
            StopReason::CallReserve => "剩余调用已留给核验和汇报".into(),
            StopReason::Budget(_) if self.answer.is_some() => {
                return self.answer.clone().unwrap_or_default();
            }
            StopReason::Budget(m) => format!("模型调用预算用尽（{m}），任务没有完成"),
            StopReason::Truncated(m) => format!("模型输出被截断（{m}），本次响应的工具调用未执行"),
            StopReason::ModelError(m) => format!("模型调用失败（{m}），任务没有完成"),
            StopReason::Cancelled(r) => format!("已按你的要求停止（{r}），停在第 {} 步", self.steps),
            StopReason::PlanDeviation(m) => format!("偏离计划，已停下等你决定（{m}），任务没有完成"),
        };
        let mut s = format!("（{why}。）\n");
        if !self.tool_calls.is_empty() {
            s.push_str(&format!("已做：{}。已经生效的操作不会回滚。\n", self.done_summary()));
        }
        if let Some(p) = &self.plan {
            let mut waiting: Vec<String> = Vec::new();
            if !p.awaiting.is_empty() {
                waiting.push(format!("{} 步待审批", p.awaiting.len()));
            }
            if !p.unsettled.is_empty() {
                waiting.push(format!("{} 步结果未知、待对账", p.unsettled.len()));
            }
            let awaiting = if waiting.is_empty() {
                String::new()
            } else {
                format!("（另有 {}）", waiting.join("，"))
            };
            s.push_str(&format!(
                "计划覆盖：{} / {} 步{awaiting}；计划外调用：{}。\n",
                p.covered.len(),
                p.covered.len() + p.awaiting.len() + p.unsettled.len() + p.uncovered.len(),
                if p.off_plan.is_empty() {
                    "无".into()
                } else {
                    p.off_plan.join("、")
                }
            ));
        }
        if !self.subagents.is_empty() {
            s.push_str(&format!("启动过的子代理：{}（`hatch agents show <id>` 查看）。\n", self.subagents.join(", ")));
        }
        if !self.approvals.is_empty() {
            s.push_str(&format!("等待你确认的动作：{}。\n", self.approvals.join(", ")));
        }
        s.push_str("没做完的部分需要继续：直接追问“继续”即可，已完成的步骤不会重复。");
        s
    }
}

#[cfg(test)]
#[path = "../tests/unit/report.rs"]
mod tests;
