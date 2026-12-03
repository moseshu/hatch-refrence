//! Aggregate publication diagnostics, independent of the scored task verdict.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct PublicationMetrics {
    pub task_rounds: usize,
    pub proposed: usize,
    pub attempted: usize,
    pub accepted: usize,
    pub registry_known: usize,
    pub visible_targets: usize,
    pub candidates: usize,
    pub correct_candidates: usize,
    pub correct_deliveries: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete_deliveries: Option<usize>,
    pub verification_blocked: usize,
    pub correct_candidates_blocked: usize,
}

impl PublicationMetrics {
    pub fn add(&mut self, other: &Self) {
        if self.task_rounds == 0 {
            *self = other.clone();
            return;
        }
        self.task_rounds += other.task_rounds;
        self.proposed += other.proposed;
        self.attempted += other.attempted;
        self.accepted += other.accepted;
        self.registry_known += other.registry_known;
        self.visible_targets += other.visible_targets;
        self.candidates += other.candidates;
        self.correct_candidates += other.correct_candidates;
        self.correct_deliveries += other.correct_deliveries;
        self.complete_deliveries = self
            .complete_deliveries
            .zip(other.complete_deliveries)
            .map(|(total, count)| total + count);
        self.verification_blocked += other.verification_blocked;
        self.correct_candidates_blocked += other.correct_candidates_blocked;
    }

    /// Fixed labels and counts only, safe to include in a held-out summary.
    pub fn render(&self) -> String {
        let mut summary = format!(
            "发布任务轮 {} · 模型提出登记 {} · 到达服务 {} · 服务接受 {} · 登记后有回读状态 {} · 可见目标 {}\n\n核验前答复正确 {}/{} · 最终交付正确 {} · 验证拦截 {} · 正确候选被拦截 {}",
            self.task_rounds, self.proposed, self.attempted, self.accepted,
            self.registry_known, self.visible_targets, self.correct_candidates, self.candidates,
            self.correct_deliveries, self.verification_blocked, self.correct_candidates_blocked,
        );
        if let Some(count) = self.complete_deliveries {
            summary.push_str(&format!(" · 完整交付 {count}/{}", self.task_rounds));
        }
        summary.push('\n');
        summary
    }
}

pub fn aggregate<'a>(
    metrics: impl IntoIterator<Item = &'a PublicationMetrics>,
) -> Option<PublicationMetrics> {
    let mut metrics = metrics.into_iter();
    let mut total = metrics.next()?.clone();
    for item in metrics {
        total.add(item);
    }
    Some(total)
}
