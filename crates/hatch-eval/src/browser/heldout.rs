//! Browser-specific checks before handing an independent pack to the agent.

use super::{BrowserWorld, Site};
use crate::heldout::{matches_targets, normalize_request, shares_domain, source_problems};
use crate::scorecard::Metadata;
use std::collections::BTreeSet;
use std::path::Path;

impl BrowserWorld {
    pub fn heldout_problems(&self, pack: &Path, repo_worlds: &Path) -> Vec<String> {
        let mut problems = source_problems(pack, repo_worlds, Some(&self.persona.email));
        if !problems.is_empty() {
            return problems;
        }
        let Ok(Some(metadata)) = Metadata::load(pack) else {
            return vec!["留出浏览器世界缺少有效的 capabilities.json".into()];
        };
        let Ok(worlds) = std::fs::read_dir(repo_worlds) else {
            return vec!["无法读取开发集，不能检查独立性".into()];
        };
        let worlds: Vec<_> = worlds.flatten().map(|entry| entry.path()).collect();
        let public_requests: BTreeSet<_> = worlds
            .iter()
            .filter_map(|path| BrowserWorld::load(path).ok())
            .flat_map(|world| {
                world
                    .tasks
                    .into_iter()
                    .map(|t| normalize_request(&t.prompt))
            })
            .collect();
        if shares_domain(&metadata, &worlds) {
            problems.push("留出浏览器世界复用了开发集领域".into());
        }
        let reused = self
            .tasks
            .iter()
            .filter(|task| public_requests.contains(&normalize_request(&task.prompt)))
            .count();
        if reused > 0 {
            problems.push(format!("有 {reused} 条浏览器请求与开发集重复"));
        }

        problems.extend(self.target_problems(&metadata));
        problems
    }

    fn target_problems(&self, metadata: &Metadata) -> Vec<String> {
        let mut problems = Vec::new();
        let targets = match &self.site {
            Site::Basic => return vec!["留出浏览器世界需要夹具定义的站点".into()],
            Site::Registration(_) => super::registration::TARGET_CHECKS,
            Site::Shopping(_) => super::shopping::TARGET_CHECKS,
        };
        let task_ids: BTreeSet<_> = self.tasks.iter().map(|task| &task.id).collect();
        if self.name != metadata.world || !metadata.tasks.keys().eq(task_ids) {
            problems.push("浏览器能力标注与世界名或任务不一致".into());
            return problems;
        }
        if !metadata.suite_checks.is_empty() {
            problems.push("浏览器世界没有可归属的全局检查".into());
        }
        for (index, task) in self.tasks.iter().enumerate() {
            let checks = targets
                .iter()
                .map(|(label, abilities)| (format!("{}：{label}", task.id), *abilities));
            if !matches_targets(metadata, &task.id, checks) {
                problems.push(format!(
                    "浏览器目标 {} 的实测检查或能力归属不完整",
                    index + 1
                ));
            }
            if !task.prompt.contains("{base}") {
                problems.push(format!("浏览器目标 {} 缺少本轮站点入口", index + 1));
            }
        }
        problems
    }
}

#[cfg(test)]
#[path = "../../tests/unit/browser/heldout.rs"]
mod tests;
