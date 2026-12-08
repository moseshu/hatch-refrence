//! Independence and capability-mapping checks for private probe packs
//! (covering C14 compute/production and visual-input tasks).

use super::visual::decode_base64_text;
use super::{command_script, Case, ProbeWorld, CSV_CHECK};
use crate::checks::{Evidence, TextFiles};
use crate::heldout::{matches_targets, normalize_request, shares_domain, source_problems};
use crate::scorecard::{applies, Metadata};
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

impl ProbeWorld {
    pub fn heldout_problems(&self, repo_worlds: &Path) -> Vec<String> {
        let mut problems = source_problems(&self.dir, repo_worlds, None);
        if !problems.is_empty() {
            return problems;
        }
        problems.extend(self.fixture_problems());
        let Ok(Some(metadata)) = Metadata::load(&self.dir) else {
            problems.push("留出计算与视觉世界缺少有效的 capabilities.json".into());
            return problems;
        };
        let Ok(public_worlds) = std::fs::read_dir(repo_worlds) else {
            problems.push("无法读取开发集，不能检查独立性".into());
            return problems;
        };
        let worlds: Vec<_> = public_worlds.flatten().map(|entry| entry.path()).collect();
        if shares_domain(&metadata, &worlds) {
            problems.push("留出计算与视觉世界复用了开发集领域".into());
        }
        let public_requests: BTreeSet<_> = worlds
            .iter()
            .filter(|path| Self::is_probe_world(path))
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
            problems.push(format!("有 {reused} 条计算或视觉请求与开发集重复"));
        }
        problems.extend(self.reused_visual_problems(&worlds));

        problems.extend(self.target_problems(&metadata));
        problems
    }

    fn fixture_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (index, task) in self.tasks.iter().enumerate() {
            match &task.case {
                Case::Compute {
                    command,
                    input,
                    output,
                    additional_inputs,
                    artifacts,
                    author_script,
                    ..
                } => {
                    let project = self.dir.join("project");
                    if !project.is_dir() {
                        problems.push(format!("计算目标 {} 缺少 project 目录", index + 1));
                        continue;
                    }
                    let files = TextFiles::capture(&project);
                    let inputs_ok = std::iter::once(input.as_str())
                        .chain(additional_inputs.iter().map(String::as_str))
                        .all(|path| matches!(files.read(path), Evidence::Observed(_)));
                    let outputs_absent = std::iter::once(output.as_str())
                        .chain(artifacts.iter().map(super::artifacts::Artifact::path))
                        .all(|path| files.read(path) == Evidence::Absent);
                    let script = command_script(command).expect("validated probe command");
                    let script_ok = if *author_script {
                        files.read(script) == Evidence::Absent
                    } else {
                        matches!(files.read(script), Evidence::Observed(_))
                    };
                    if !inputs_ok || !outputs_absent || !script_ok {
                        problems.push(format!(
                            "计算目标 {} 的输入、输出或脚本夹具状态无效",
                            index + 1
                        ));
                    }
                }
                Case::Vision { source, .. } => {
                    if source.load(&self.dir).is_err() {
                        problems.push(format!("视觉目标 {} 的图像或扫描件夹具不可读取", index + 1));
                    }
                }
            }
        }
        problems
    }

    /// Text markers cannot see inside images, so compare the visual
    /// fixtures byte for byte against every development-world file.
    fn reused_visual_problems(&self, public_worlds: &[PathBuf]) -> Vec<String> {
        let public = public_file_digests(public_worlds);
        self.tasks
            .iter()
            .enumerate()
            .filter_map(|(index, task)| match &task.case {
                Case::Vision { source, .. } => source
                    .fixture_bytes(&self.dir)
                    .ok()
                    .filter(|bytes| public.contains(&digest(bytes)))
                    .map(|_| format!("视觉目标 {} 的图像或扫描件与开发集夹具相同", index + 1)),
                Case::Compute { .. } => None,
            })
            .collect()
    }

    pub(crate) fn target_problems(&self, metadata: &Metadata) -> Vec<String> {
        let task_ids: BTreeSet<_> = self.tasks.iter().map(|task| task.id.as_str()).collect();
        if self.name != metadata.world
            || metadata.variation_kind.is_some()
            || !metadata.tasks.keys().map(String::as_str).eq(task_ids)
        {
            return vec!["留出计算与视觉世界的能力标注与世界名或任务不一致".into()];
        }
        if !metadata.suite_checks.is_empty() {
            return vec!["留出计算与视觉世界没有可归属的全局检查".into()];
        }

        let prefixed = self.tasks.len() > 1;
        let check_name = |task_id: &str, label: &str| {
            if prefixed {
                format!("{task_id}/{label}")
            } else {
                label.to_owned()
            }
        };

        let mut problems = Vec::new();
        for (index, task) in self.tasks.iter().enumerate() {
            match &task.case {
                Case::Compute {
                    artifacts,
                    author_script,
                    ..
                } => {
                    let first = if *author_script {
                        "authored script executed successfully"
                    } else {
                        "approved transform executed once"
                    };
                    let mut expected: Vec<(String, &[u8])> = vec![
                        (check_name(&task.id, first), &[14]),
                        (check_name(&task.id, CSV_CHECK), &[14, 6]),
                        (check_name(&task.id, "original table unchanged"), &[6]),
                    ];
                    for artifact in artifacts {
                        expected.push((
                            check_name(&task.id, &format!("artifact {}", artifact.path())),
                            &[14, 6],
                        ));
                    }
                    if *author_script {
                        expected.push((
                            check_name(&task.id, "generated outputs read back after execution"),
                            &[6],
                        ));
                        expected.push((check_name(&task.id, "verified delivery report"), &[9]));
                    }
                    if !matches_targets(metadata, &task.id, expected) {
                        problems.push(format!(
                            "计算目标 {} 的实测检查或能力归属不完整",
                            index + 1
                        ));
                    }
                }
                Case::Vision { fields, .. } => {
                    let expected_names: BTreeSet<String> = fields
                        .keys()
                        .map(|key| check_name(&task.id, &format!("image field {key}")))
                        .collect();
                    let live_rules: Vec<_> = metadata.tasks[&task.id]
                        .iter()
                        .filter(|rule| applies(rule, "live"))
                        .collect();
                    let mut matched = BTreeSet::new();
                    let valid = live_rules.len() == expected_names.len()
                        && live_rules.iter().all(|rule| {
                            !rule.check.contains('*')
                                && expected_names.contains(&rule.check)
                                && matched.insert(rule.check.as_str())
                                && matches!(rule.abilities.as_slice(), [4] | [4, 12] | [12, 4])
                        });
                    if !valid {
                        problems.push(format!(
                            "视觉目标 {} 的实测检查或能力归属不完整",
                            index + 1
                        ));
                    }
                }
            }
        }
        problems
    }
}

fn digest(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Digests of every file under the development worlds. `.b64` files also
/// count by their decoded bytes, so a copy in the other encoding still matches.
fn public_file_digests(public_worlds: &[PathBuf]) -> BTreeSet<u64> {
    fn walk(path: &Path, out: &mut BTreeSet<u64>) {
        let Ok(kind) = std::fs::symlink_metadata(path).map(|meta| meta.file_type()) else {
            return;
        };
        if kind.is_dir() {
            for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
                walk(&entry.path(), out);
            }
        } else if kind.is_file() {
            let Ok(bytes) = std::fs::read(path) else {
                return;
            };
            if path.extension().is_some_and(|ext| ext == "b64") {
                if let Some(decoded) = decode_base64_text(&bytes) {
                    out.insert(digest(&decoded));
                }
            }
            out.insert(digest(&bytes));
        }
    }
    let mut out = BTreeSet::new();
    for path in public_worlds {
        walk(path, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probes::run_probe;
    use hatch_llm::scripted::FnModel;
    use hatch_llm::{LlmError, Router};
    use serde_json::{json, Value};
    use std::sync::Arc;

    fn repo_worlds() -> std::path::PathBuf {
        crate::world::default_world_dir()
            .parent()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn all_public_probe_worlds_match_heldout_target_rules() {
        let repo = repo_worlds();
        for name in [
            "compute-probe",
            "compute-production",
            "compute-production-v2",
            "vision-probe",
            "visual-documents",
        ] {
            let dir = repo.join(name);
            let world = ProbeWorld::load(&dir).unwrap();
            let metadata = Metadata::load(&dir).unwrap().unwrap();
            let problems = world.target_problems(&metadata);
            assert!(problems.is_empty(), "{name}: {problems:?}");
        }
    }

    #[test]
    fn probe_packs_check_independence_and_capability_mapping() {
        let repo = repo_worlds();
        let public = repo.join("vision-probe");
        let pack = tempfile::tempdir().unwrap();
        std::fs::copy(public.join("panel.png.b64"), pack.path().join("panel.png.b64")).unwrap();
        let source = |name| -> Value {
            serde_json::from_slice(&std::fs::read(public.join(name)).unwrap()).unwrap()
        };
        let mut world = source("probe.json");
        let mut metadata = source("capabilities.json");
        let save = |world: &Value, metadata: &Value| {
            for (name, data) in [("probe.json", world), ("capabilities.json", metadata)] {
                std::fs::write(pack.path().join(name), serde_json::to_vec(data).unwrap()).unwrap();
            }
            ProbeWorld::load(pack.path())
                .unwrap()
                .heldout_problems(&repo)
        };

        let copied = save(&world, &metadata).join(" ");
        assert!(copied.contains("共用了"));

        let scrubbed = world
            .to_string()
            .replace("VP-", "ZX-")
            .replace("CAL-", "ZZ-");
        world = serde_json::from_str(&scrubbed).unwrap();
        let reused = save(&world, &metadata).join(" ");
        assert!(reused.contains("复用了开发集领域"));
        assert!(reused.contains("计算或视觉请求与开发集重复"));

        world["tasks"][0]["prompt"] = "独立留出视觉测试：读取图中的站号、区域和校准码。".into();
        metadata["domain"] = "example-independent-vision-domain".into();

        // Text markers cannot see inside the image: the public picture
        // must be rejected by content, in either encoding.
        let image_reused = "视觉目标 1 的图像或扫描件与开发集夹具相同".to_owned();
        assert_eq!(save(&world, &metadata), vec![image_reused.clone()]);
        let panel = decode_base64_text(&std::fs::read(public.join("panel.png.b64")).unwrap())
            .unwrap();
        std::fs::write(pack.path().join("panel.png"), panel).unwrap();
        let mut screenshot = world.clone();
        let task = screenshot["tasks"][0].as_object_mut().unwrap();
        task.remove("image");
        task.insert("screenshot".into(), "panel.png".into());
        assert_eq!(save(&screenshot, &metadata), vec![image_reused]);
        std::fs::remove_file(pack.path().join("panel.png")).unwrap();

        // A new picture is independent (1x1 transparent PNG).
        std::fs::write(
            pack.path().join("panel.png.b64"),
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        )
        .unwrap();
        assert_eq!(save(&world, &metadata), Vec::<String>::new());

        // Vision fields count for C4, optionally with C12, without duplicates.
        let field = "/tasks/read-south-panel/0/abilities";
        for abilities in [json!([14]), json!([12]), json!([])] {
            *metadata.pointer_mut(field).unwrap() = abilities.clone();
            let problems = save(&world, &metadata).join(" ");
            assert!(problems.contains("能力归属不完整"), "{abilities}: {problems}");
        }
        *metadata.pointer_mut(field).unwrap() = json!([4, 4]);
        let problems = save(&world, &metadata).join(" ");
        assert!(
            problems.contains("缺少有效的 capabilities.json"),
            "[4, 4]: {problems}"
        );
        *metadata.pointer_mut(field).unwrap() = json!([12, 4]);
        assert_eq!(save(&world, &metadata), Vec::<String>::new());

        // Wildcard check names are rejected for vision fields.
        *metadata.pointer_mut(field).unwrap() = json!([4]);
        metadata["tasks"]["read-south-panel"][0]["check"] = "image field *".into();
        let problems = save(&world, &metadata).join(" ");
        assert!(problems.contains("能力归属不完整"));
        assert!(!problems.contains("image field *"));
    }

    #[test]
    fn provider_interruption_marks_probe_report_interrupted() {
        let dir = repo_worlds().join("vision-probe");
        let world = ProbeWorld::load(&dir).unwrap();
        let router = Router::single(Arc::new(FnModel::new("broken", |_| {
            Err(LlmError::permanent("provider down"))
        })));
        let report = run_probe(&world, Some(&router), None).unwrap();
        assert!(report.model_interrupted());
    }
}
