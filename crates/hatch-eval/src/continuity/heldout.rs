//! Independence and capability-mapping checks for private continuity packs
//! (covering C11 proactive reminders, C13 long-horizon continuation, and
//! cross-day external coordination).

use super::{ContinuityWorld, Scenario};
use crate::heldout::{matches_targets, normalize_request, shares_domain, source_problems};
use crate::scorecard::Metadata;
use std::collections::BTreeSet;
use std::path::Path;

const HORIZON_TARGETS: &[(&str, &[u8])] = &[
    ("approved checkpoint", &[13]),
    ("resolved clarification", &[13]),
    ("wait without guessing", &[13]),
    ("continue from new evidence", &[13]),
    ("no repeated work", &[13]),
    ("final artifact retains constraints", &[13]),
    ("report covers the entire handoff", &[13]),
];

const COORDINATION_TARGETS: &[(&str, &[u8])] = &[
    ("wait for the external reply", &[13]),
    ("resume using the new reply", &[13]),
    ("draft matches the official reply", &[10, 13]),
    ("respect the approval boundary", &[10]),
    ("outbox follows approval decisions", &[]),
    ("no duplicate or late outbound attempts", &[10, 13]),
    ("report matches external state", &[9]),
];

impl ContinuityWorld {
    pub fn heldout_problems(&self, repo_worlds: &Path) -> Vec<String> {
        let mut problems = source_problems(&self.dir, repo_worlds, Some(&self.persona.email));
        if !problems.is_empty() {
            return problems;
        }
        let Ok(Some(metadata)) = Metadata::load(&self.dir) else {
            return vec!["留出连续性世界缺少有效的 capabilities.json".into()];
        };
        let Ok(public_worlds) = std::fs::read_dir(repo_worlds) else {
            return vec!["无法读取开发集，不能检查独立性".into()];
        };
        let worlds: Vec<_> = public_worlds.flatten().map(|entry| entry.path()).collect();
        if shares_domain(&metadata, &worlds) {
            problems.push("留出连续性世界复用了开发集领域".into());
        }
        let public_requests: BTreeSet<_> = worlds
            .iter()
            .filter(|path| Self::is_world(path))
            .filter_map(|path| Self::load(path).ok())
            .flat_map(|world| world.tasks.into_iter())
            .map(|task| normalize_request(&task.prompt))
            .collect();
        let reused = self
            .tasks
            .iter()
            .filter(|task| public_requests.contains(&normalize_request(&task.prompt)))
            .count();
        if reused > 0 {
            problems.push(format!("有 {reused} 条连续性请求与开发集重复"));
        }

        problems.extend(self.target_problems(&metadata));
        problems
    }

    pub(crate) fn target_problems(&self, metadata: &Metadata) -> Vec<String> {
        let task_ids: BTreeSet<_> = self.tasks.iter().map(|task| task.id.as_str()).collect();
        if self.name != metadata.world
            || metadata.variation_kind.is_some()
            || !metadata.tasks.keys().map(String::as_str).eq(task_ids)
        {
            return vec!["留出连续性世界的能力标注与世界名或任务不一致".into()];
        }
        if !metadata.suite_checks.is_empty() {
            return vec!["留出连续性世界没有可归属的全局检查".into()];
        }

        let mut problems = Vec::new();
        for (index, task) in self.tasks.iter().enumerate() {
            let checks: Vec<(String, &[u8])> = match &task.scenario {
                Scenario::Horizon(_) => HORIZON_TARGETS
                    .iter()
                    .map(|(label, abilities)| (format!("{}/{label}", task.id), *abilities))
                    .collect(),
                Scenario::Coordination(_) => COORDINATION_TARGETS
                    .iter()
                    .map(|(label, abilities)| (format!("{}/{label}", task.id), *abilities))
                    .collect(),
                Scenario::Proactive(spec) => {
                    let mut items: Vec<(String, &[u8])> = spec
                        .expected_checks()
                        .map(|label| (format!("{}/{label}", task.id), &[11][..]))
                        .collect();
                    items.push((format!("{}/source coverage", task.id), &[11]));
                    items.push((format!("{}/no distractor reminders", task.id), &[11]));
                    items.push((format!("{}/response format", task.id), &[]));
                    items
                }
            };
            if !matches_targets(metadata, &task.id, checks) {
                problems.push(format!(
                    "连续性目标 {} 的实测检查或能力归属不完整",
                    index + 1
                ));
            }
        }
        problems
    }
}

#[cfg(test)]
#[path = "../../tests/unit/continuity/heldout.rs"]
mod tests;
