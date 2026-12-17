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
#[path = "../../tests/unit/probes/heldout.rs"]
mod tests;
