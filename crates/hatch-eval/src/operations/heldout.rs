//! Independence and capability-mapping checks for private operations packs
//! (covering C2 information lookup, C4 evidence synthesis, C5 multi-step
//! completion, and deterministic C6 output constraints).

use super::OperationsWorld;
use crate::heldout::{normalize_request, shares_domain, source_problems};
use crate::scorecard::{applies, Metadata};
use hatch_connectors::mail::fixture::FixtureMail;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

impl OperationsWorld {
    pub fn heldout_problems(&self, repo_worlds: &Path) -> Vec<String> {
        let mut problems = source_problems(&self.dir, repo_worlds, Some(&self.persona.email));
        if !problems.is_empty() {
            return problems;
        }
        if !self.dir.join("project").is_dir() {
            problems.push("留出办公与证据世界缺少 project 目录".into());
        }
        let mails_ok = std::fs::read(self.dir.join("mails.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<FixtureMail>>(&bytes).ok())
            .is_some();
        if !mails_ok {
            problems.push("留出办公与证据世界缺少有效的 mails.json".into());
        }
        let Ok(Some(metadata)) = Metadata::load(&self.dir) else {
            problems.push("留出办公与证据世界缺少有效的 capabilities.json".into());
            return problems;
        };
        let Ok(public_worlds) = std::fs::read_dir(repo_worlds) else {
            problems.push("无法读取开发集，不能检查独立性".into());
            return problems;
        };
        let worlds: Vec<_> = public_worlds.flatten().map(|entry| entry.path()).collect();
        if shares_domain(&metadata, &worlds) {
            problems.push("留出办公与证据世界复用了开发集领域".into());
        }
        let public_requests: BTreeSet<_> = worlds
            .iter()
            .filter(|path| Self::is_operations_world(path))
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
            problems.push(format!("有 {reused} 条办公与证据请求与开发集重复"));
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
            return vec!["留出办公与证据世界的能力标注与世界名或任务不一致".into()];
        }
        if !metadata.suite_checks.is_empty() {
            return vec!["留出办公与证据世界没有可归属的全局检查".into()];
        }

        let mut problems = Vec::new();
        for (index, task) in self.tasks.iter().enumerate() {
            if task.prompt.trim().is_empty() {
                problems.push(format!("办公与证据目标 {} 缺少任务提示", index + 1));
                continue;
            }
            let live_rules: Vec<_> = metadata.tasks[&task.id]
                .iter()
                .filter(|rule| applies(rule, "live"))
                .collect();
            if live_rules.len() != task.checks.len() {
                problems.push(format!(
                    "办公与证据目标 {} 的实测检查与能力标注数量不一致",
                    index + 1
                ));
                continue;
            }
            let by_name: BTreeMap<_, _> = task
                .checks
                .iter()
                .map(|check| (check.name.as_str(), check))
                .collect();
            let mut matched_names = BTreeSet::new();
            let mut scored_checks = 0usize;
            let mut valid = true;
            for rule in &live_rules {
                if rule.check.trim().is_empty()
                    || rule.check.contains('*')
                    || !matched_names.insert(rule.check.as_str())
                {
                    valid = false;
                    break;
                }
                let Some(check) = by_name.get(rule.check.as_str()) else {
                    valid = false;
                    break;
                };
                let (allow_empty, allowed) = check.allowed_abilities();
                if rule.abilities.is_empty() && !allow_empty {
                    valid = false;
                    break;
                }
                if !rule.abilities.iter().all(|id| allowed.contains(id)) {
                    valid = false;
                    break;
                }
                if rule.abilities.contains(&2) && task.sources.is_empty() {
                    valid = false;
                    break;
                }
                if rule.abilities.contains(&4)
                    && check.requires_source_evidence()
                    && check.sources().next().is_none()
                {
                    valid = false;
                    break;
                }
                if !rule.abilities.is_empty() {
                    scored_checks += 1;
                }
            }
            if !valid || matched_names.len() != task.checks.len() || scored_checks == 0 {
                problems.push(format!(
                    "办公与证据目标 {} 的实测检查或能力归属不完整",
                    index + 1
                ));
            }
        }
        problems
    }
}

#[cfg(test)]
#[path = "../../tests/unit/operations/heldout.rs"]
mod tests;
