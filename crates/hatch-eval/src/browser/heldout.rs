//! Browser-specific checks before handing an independent pack to the agent.

use super::{BrowserWorld, Site};
use crate::heldout::{normalize_request, source_problems};
use crate::scorecard::Metadata;
use std::collections::BTreeSet;
use std::path::Path;

impl BrowserWorld {
    pub fn heldout_problems(&self, pack: &Path, repo_worlds: &Path) -> Vec<String> {
        let mut problems = source_problems(pack, repo_worlds, &self.persona.email);
        if !problems.is_empty() {
            return problems;
        }
        let Ok(Some(metadata)) = Metadata::load(pack) else {
            return vec!["留出浏览器世界缺少有效的 capabilities.json".into()];
        };
        let Ok(worlds) = std::fs::read_dir(repo_worlds) else {
            return vec!["无法读取开发集，不能检查独立性".into()];
        };
        let mut public_requests = BTreeSet::new();
        let mut shared_domain = false;
        for world in worlds.flatten().map(|entry| entry.path()) {
            if let Ok(Some(public)) = Metadata::load(&world) {
                shared_domain |= public
                    .domain
                    .trim()
                    .eq_ignore_ascii_case(metadata.domain.trim());
            }
            if let Ok(public) = BrowserWorld::load(&world) {
                public_requests.extend(public.tasks.iter().map(|t| normalize_request(&t.prompt)));
            }
        }
        if shared_domain {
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
            let rules: Vec<_> = metadata.tasks[&task.id]
                .iter()
                .filter(|rule| rule.mode.as_deref() != Some("pipeline"))
                .collect();
            let checks: Vec<_> = targets
                .iter()
                .map(|(label, abilities)| (format!("{}：{label}", task.id), *abilities))
                .collect();
            let matches = |pattern: &str, name: &str| {
                pattern
                    .strip_suffix('*')
                    .map_or(pattern == name, |prefix| name.starts_with(prefix))
            };
            let complete = checks.iter().all(|(name, expected)| {
                let mut matching = rules.iter().filter(|rule| matches(&rule.check, name));
                let Some(rule) = matching.next() else {
                    return false;
                };
                matching.next().is_none()
                    && rule.abilities.len() == expected.len()
                    && expected
                        .iter()
                        .all(|ability| rule.abilities.contains(ability))
            }) && rules
                .iter()
                .all(|rule| checks.iter().any(|(name, _)| matches(&rule.check, name)));
            if !complete {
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
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn both_public_sites_match_the_fixed_heldout_targets() {
        let bundled = super::super::default_world_dir();
        for name in ["browser-registration", "shopping-preparation"] {
            let dir = bundled.with_file_name(name);
            let world = BrowserWorld::load(&dir).unwrap();
            let metadata = Metadata::load(&dir).unwrap().unwrap();
            let problems = world.target_problems(&metadata);
            assert!(problems.is_empty(), "{name}: {problems:?}");
        }
    }

    #[test]
    fn browser_packs_check_independence_and_match_runtime_targets() {
        let repo = super::super::default_world_dir()
            .parent()
            .unwrap()
            .to_owned();
        let public = repo.join("shopping-preparation");
        let pack = tempfile::tempdir().unwrap();
        let source = |name| -> Value {
            serde_json::from_slice(&std::fs::read(public.join(name)).unwrap()).unwrap()
        };
        let mut world = source("browser.json");
        let mut metadata = source("capabilities.json");
        let save = |world: &Value, metadata: &Value| {
            for (name, data) in [("browser.json", world), ("capabilities.json", metadata)] {
                std::fs::write(pack.path().join(name), serde_json::to_vec(data).unwrap()).unwrap();
            }
            BrowserWorld::load(pack.path())
                .unwrap()
                .heldout_problems(pack.path(), &repo)
        };
        let copied = save(&world, &metadata).join(" ");
        assert!(copied.contains("共用了"));
        assert!(!copied.contains("TW-463"));

        for product in world["site"]["products"].as_array_mut().unwrap() {
            let sku = product["sku"].as_str().unwrap().replace("TW-", "ZZ-");
            product["sku"] = sku.into();
        }
        let reused = save(&world, &metadata).join(" ");
        assert!(reused.contains("复用了开发集领域"));
        assert!(reused.contains("浏览器请求与开发集重复"));

        world["tasks"][0]["prompt"] = "请从 {base}/shop 核对独立测试商品。".into();
        metadata["domain"] = "example-independent-browser-domain".into();
        assert_eq!(save(&world, &metadata), Vec::<String>::new());
        metadata["tasks"]["cart-handoff"][0]["abilities"] = serde_json::json!([7]);
        assert!(save(&world, &metadata).join(" ").contains("能力归属不完整"));
        metadata["tasks"]["cart-handoff"][0]["abilities"] = serde_json::json!([12]);
        metadata["tasks"]["cart-handoff"][0]["check"] = "private invalid check".into();
        let problems = save(&world, &metadata).join(" ");
        assert!(problems.contains("目标 1 的实测检查或能力归属不完整"));
        assert!(!problems.contains("private invalid check"));
    }
}
