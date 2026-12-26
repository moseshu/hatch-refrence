//! Checks a private pack before a model is paid to run it. Messages carry
//! counts and positions only, never task text, names or answers.

use super::run::{play, Player};
use super::{score, ActionsWorld, Protocols, Task};
use crate::heldout::{matches_targets, normalize_request, shares_domain, source_problems};
use crate::report::Check;
use crate::scorecard::Metadata;
use std::collections::BTreeSet;
use std::path::Path;

impl ActionsWorld {
    /// Plays the reference solutions, so both proposal protocols must be on
    /// (see [`Protocols::enable_all`]).
    pub fn heldout_problems(&self, pack: &Path, repo_worlds: &Path) -> Vec<String> {
        let mut problems = source_problems(pack, repo_worlds, None);
        if !problems.is_empty() {
            return problems;
        }
        let Ok(Some(metadata)) = Metadata::load(pack) else {
            return vec!["留出工具与提议世界缺少有效的 capabilities.json".into()];
        };
        let Ok(worlds) = std::fs::read_dir(repo_worlds) else {
            return vec!["无法读取开发集，不能检查独立性".into()];
        };
        let worlds: Vec<_> = worlds.flatten().map(|entry| entry.path()).collect();
        if shares_domain(&metadata, &worlds) {
            problems.push("留出工具与提议世界复用了开发集领域".into());
        }
        let public: Vec<Self> =
            worlds.iter().filter_map(|path| Self::load(path).ok()).collect();
        problems.extend(self.reuse_problems(&public));

        let ids: BTreeSet<_> = self.tasks.iter().map(|task| &task.id).collect();
        if metadata.world != self.name || !metadata.tasks.keys().eq(ids) {
            problems.push("能力标注与世界名或任务不一致".into());
            return problems;
        }
        if !metadata.suite_checks.is_empty() {
            problems.push("工具与提议世界没有可归属的全局检查".into());
        }
        for (number, task) in (1..).zip(&self.tasks) {
            let checks = (0..task.turns.len()).flat_map(|index| {
                score::labels(task, index)
                    .into_iter()
                    .map(move |(label, abilities)| (score::check_name(task, index, label), abilities))
            });
            if !matches_targets(&metadata, &task.id, checks) {
                problems.push(format!("第 {number} 题的检查或能力归属不完整"));
            }
        }
        problems.extend(self.solvability_problems());
        problems
    }

    fn reuse_problems(&self, public: &[Self]) -> Vec<String> {
        fn said(world: &ActionsWorld) -> impl Iterator<Item = String> + '_ {
            world
                .tasks
                .iter()
                .flat_map(|task| &task.turns)
                .map(|turn| normalize_request(&turn.user))
        }
        fn surface(world: &ActionsWorld) -> impl Iterator<Item = String> + '_ {
            world.tasks.iter().flat_map(|task| &task.tools).flat_map(|tool| {
                [tool.name.clone(), normalize_request(&tool.description).to_lowercase()]
            })
        }
        let mut problems = Vec::new();
        let known: BTreeSet<_> = public.iter().flat_map(said).collect();
        let reused = said(self).filter(|text| known.contains(text)).count();
        if reused > 0 {
            problems.push(format!("有 {reused} 条用户请求与开发集重复"));
        }
        let known: BTreeSet<_> = public.iter().flat_map(surface).collect();
        let reused = surface(self).filter(|text| known.contains(text)).count();
        if reused > 0 {
            problems.push(format!("有 {reused} 处工具名或说明与开发集重复"));
        }
        problems
    }

    /// The reference solution must pass every check, and an agent that does
    /// nothing must fail each task somewhere.
    fn solvability_problems(&self) -> Vec<String> {
        if !Protocols::current().covers(self.protocols_needed()) {
            return vec!["预检没有打开参考解法所需的提议开关".into()];
        }
        let (Ok(solved), Ok(idle)) = (play(self, Player::Reference), play(self, Player::Inert))
        else {
            return vec!["参考解法无法运行，请先用流水线模式调试题包".into()];
        };
        let mut problems = Vec::new();
        for (number, task) in (1..).zip(&self.tasks) {
            if !passes(task, &solved.checks) {
                problems.push(format!("第 {number} 题的参考解法没有通过自己的检查"));
            }
            if passes(task, &idle.checks) {
                problems.push(format!("第 {number} 题什么都不做也能通过"));
            }
        }
        problems
    }
}

fn passes(task: &Task, checks: &[Check]) -> bool {
    let prefix = format!("{}/", task.id);
    checks
        .iter()
        .filter(|check| check.name.starts_with(&prefix))
        .all(|check| check.passed)
}
