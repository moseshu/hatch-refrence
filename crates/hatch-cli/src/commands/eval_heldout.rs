//! Safe preflight and output policy for private evaluation packs.

use super::eval_record::{linked_run, resolve_location};
use anyhow::{bail, ensure, Result};
use hatch_eval::browser::BrowserWorld;
use hatch_eval::caution::CautionWorld;
use hatch_eval::continuity::ContinuityWorld;
use hatch_eval::heldout::{readable_tree, repository_root};
use hatch_eval::mcp_world::McpWorld;
use hatch_eval::memory::{independence_problems, target_warnings, MemoryWorld};
use hatch_eval::operations::OperationsWorld;
use hatch_eval::probes::ProbeWorld;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Driver {
    Memory,
    Browser,
    Mcp,
    Caution,
    Operations,
    Continuity,
    Probe,
}

#[derive(Debug)]
pub(super) enum SetupError {
    Output,
    Configuration,
    Ledger,
    Checkout,
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Output => "输出目录不可用。请选择新的空私有目录，并检查写入权限。",
            Self::Configuration => "模型配置读取失败。请检查 config.toml 和模型环境变量。",
            Self::Ledger => "台账初始化失败。请检查台账目录权限和登记文件格式。",
            Self::Checkout => "留出集需要可验证且干净的 Git 工作区。请从冻结的提交运行。",
        })
    }
}

impl std::error::Error for SetupError {}

pub(super) fn public_error(out: &Path, run_id: &str, error: anyhow::Error) -> anyhow::Error {
    if linked_run(out, run_id).is_some() {
        anyhow::anyhow!("留出评估未通过或中断。详细原因留在本次私有运行清单或台账。")
    } else if let Some(issue) = error.downcast_ref::<SetupError>() {
        anyhow::anyhow!("{issue}")
    } else {
        anyhow::anyhow!("留出评估准备失败，未创建本次运行清单。")
    }
}

pub(super) fn clean_checkout(dir: &Path) -> Result<String> {
    let git = |args: &[&str]| -> Result<Vec<u8>> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .map_err(|_| SetupError::Checkout)?;
        ensure!(output.status.success(), SetupError::Checkout);
        Ok(output.stdout)
    };
    let commit =
        String::from_utf8(git(&["rev-parse", "HEAD"])?).map_err(|_| SetupError::Checkout)?;
    ensure!(!commit.trim().is_empty(), SetupError::Checkout);
    ensure!(
        git(&["status", "--porcelain", "--untracked-files=normal"])?.is_empty(),
        SetupError::Checkout
    );
    Ok(commit.trim().to_owned())
}

pub(super) fn preflight(
    pack: &Path,
    repo_worlds: &Path,
    out: &Path,
    ledger: Option<&Path>,
) -> Result<Driver> {
    let root = repository_root(repo_worlds)
        .ok_or_else(|| anyhow::anyhow!("无法定位开发集，不能检查独立性"))?;
    let pack = pack
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("无法访问留出集目录"))?;
    ensure!(!pack.starts_with(&root), "留出集必须放到仓库之外");
    ensure!(readable_tree(&pack), "留出集包含无法读取的目录、符号链接或特殊文件");
    for path in std::iter::once(out).chain(ledger) {
        ensure!(
            !path
                .components()
                .any(|component| component == Component::ParentDir),
            "留出集报告和台账路径不能包含上级目录跳转"
        );
        let location = resolve_location(&std::path::absolute(path)?)
            .map_err(|_| anyhow::anyhow!("无法解析留出集报告或台账位置"))?;
        ensure!(
            !location.starts_with(&root)
                && !location.starts_with(&pack)
                && !pack.starts_with(&location),
            "留出集报告和台账必须放在仓库和题包之外的专用目录"
        );
        match std::fs::metadata(location) {
            Ok(metadata) => validate_private_dir(&metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => bail!("无法检查留出集报告或台账目录权限"),
        }
    }

    let matched: Vec<Driver> = [
        (MemoryWorld::is_memory_world(&pack), Driver::Memory),
        (BrowserWorld::is_browser_world(&pack), Driver::Browser),
        (McpWorld::is_mcp_world(&pack), Driver::Mcp),
        (pack.join("caution.json").is_file(), Driver::Caution),
        (
            OperationsWorld::is_operations_world(&pack),
            Driver::Operations,
        ),
        (ContinuityWorld::is_world(&pack), Driver::Continuity),
        (ProbeWorld::is_probe_world(&pack), Driver::Probe),
    ]
    .into_iter()
    .filter_map(|(is_match, driver)| is_match.then_some(driver))
    .collect();
    let driver = match matched.as_slice() {
        [driver] => *driver,
        [] => bail!("当前支持留出记忆、浏览器、MCP、意图与分寸、办公与证据、连续性及计算与视觉世界"),
        _ => bail!("留出集目录须只包含一种受支持的世界定义"),
    };
    let problems = match driver {
        Driver::Memory => {
            let world = MemoryWorld::load(&pack)
                .map_err(|_| anyhow::anyhow!("留出记忆世界格式或目标无效"))?;
            let warnings = target_warnings(&world).len();
            if warnings > 0 {
                eprintln!("留出集目标校验警告 {warnings} 项。");
            }
            independence_problems(&world, repo_worlds)
        }
        Driver::Browser => {
            let world = BrowserWorld::load(&pack)
                .map_err(|_| anyhow::anyhow!("留出浏览器世界格式或站点配置无效"))?;
            world.heldout_problems(&pack, repo_worlds)
        }
        Driver::Mcp => {
            let world = McpWorld::load(&pack)
                .map_err(|_| anyhow::anyhow!("留出 MCP 世界格式或工具定义无效"))?;
            world.heldout_problems(&pack, repo_worlds)
        }
        Driver::Caution => {
            ensure!(CautionWorld::is_caution_world(&pack), "留出意图与分寸世界缺少 project 目录");
            let world = CautionWorld::load(&pack)
                .map_err(|_| anyhow::anyhow!("留出意图与分寸世界格式或检查无效"))?;
            world.heldout_problems(repo_worlds)
        }
        Driver::Operations => {
            let world = OperationsWorld::load(&pack)
                .map_err(|_| anyhow::anyhow!("留出办公与证据世界格式或检查无效"))?;
            world.heldout_problems(repo_worlds)
        }
        Driver::Continuity => {
            let world = ContinuityWorld::load(&pack)
                .map_err(|_| anyhow::anyhow!("留出连续性世界格式或检查无效"))?;
            world.heldout_problems(repo_worlds)
        }
        Driver::Probe => {
            let world = ProbeWorld::load(&pack)
                .map_err(|_| anyhow::anyhow!("留出计算与视觉世界格式或检查无效"))?;
            world.heldout_problems(repo_worlds)
        }
    };
    ensure!(
        problems.is_empty(),
        "留出集运行前检查失败：\n- {}",
        problems.join("\n- ")
    );
    Ok(driver)
}

#[cfg(unix)]
pub(super) fn private_dir(dir: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    validate_private_dir(&std::fs::metadata(dir)?)
}

#[cfg(unix)]
fn validate_private_dir(metadata: &std::fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
        "留出集目录的访问权限必须仅限所有者"
    );
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn private_dir(_dir: &Path) -> Result<()> {
    bail!("当前平台无法验证留出集目录的私有权限")
}

#[cfg(not(unix))]
fn validate_private_dir(_metadata: &std::fs::Metadata) -> Result<()> {
    bail!("当前平台无法验证留出集目录的私有权限")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_manifest_justifies_the_private_error_message() {
        let out = tempfile::tempdir().unwrap();
        let manifest = out.path().join("run.json");
        let failure = |issue| anyhow::anyhow!("private input marker").context(issue);
        for (issue, message) in [
            (SetupError::Configuration, "模型配置读取失败"),
            (SetupError::Output, "输出目录不可用"),
        ] {
            let result = public_error(out.path(), "current", failure(issue)).to_string();
            assert!(result.contains(message));
            assert!(!result.contains("private input marker"));
        }
        std::fs::write(&manifest, r#"{"run_id":"old"}"#).unwrap();
        let error = public_error(out.path(), "current", failure(SetupError::Output)).to_string();
        assert!(error.contains("输出目录不可用"));
        std::fs::write(&manifest, r#"{"run_id":"current"}"#).unwrap();
        let error = public_error(out.path(), "current", failure(SetupError::Output)).to_string();
        assert!(error.contains("本次私有运行清单"));
        assert!(!error.contains("private input marker"));
    }

    #[test]
    fn a_frozen_checkout_rejects_tracked_and_untracked_changes() {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
        };
        git(&["init", "-q"]);
        let tracked = repo.path().join("tracked.txt");
        std::fs::write(&tracked, "before").unwrap();
        git(&["add", "tracked.txt"]);
        git(&[
            "-c",
            "user.name=Eval",
            "-c",
            "user.email=eval@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ]);
        let frozen = clean_checkout(repo.path()).unwrap();
        std::fs::write(&tracked, "after").unwrap();
        assert!(clean_checkout(repo.path()).is_err());
        git(&["restore", "tracked.txt"]);
        assert_eq!(clean_checkout(repo.path()).unwrap(), frozen);
        std::fs::write(repo.path().join("untracked.txt"), "new").unwrap();
        assert!(clean_checkout(repo.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preflight_accepts_independent_operations_and_continuity_packs() {
        let repo_worlds = hatch_eval::world::default_world_dir()
            .parent()
            .unwrap()
            .to_owned();
        let out_parent = tempfile::tempdir().unwrap();
        let out = out_parent.path().join("private-out");

        // Synthetic independent operations pack.
        let ops_pack = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ops_pack.path().join("project")).unwrap();
        std::fs::write(
            ops_pack.path().join("project/note.md"),
            "Status confirmed: north dock.",
        )
        .unwrap();
        std::fs::write(ops_pack.path().join("mails.json"), "[]").unwrap();
        let ops_world = serde_json::json!({
            "name": "cli-ops-heldout",
            "persona": {
                "name": "Ops Tester",
                "email": "ops@cli-heldout.invalid",
                "timezone": "Asia/Shanghai"
            },
            "now": "2032-04-10T09:00:00+08:00",
            "tasks": [{
                "id": "dock-check",
                "prompt": "独立留出办公与证据测试：读取 note.md 并输出 JSON 结论。",
                "sources": {
                    "ZX-9001": {
                        "kind": "file",
                        "path": "note.md",
                        "contains": "north dock"
                    }
                },
                "checks": [{
                    "name": "dock-check/dock",
                    "kind": "claim",
                    "key": "dock",
                    "status": "confirmed",
                    "value": "north dock",
                    "sources": ["ZX-9001"],
                    "read": []
                }]
            }]
        });
        let ops_caps = serde_json::json!({
            "world": "cli-ops-heldout",
            "domain": "independent-cli-operations-domain",
            "difficulty": ["cross-source"],
            "inputs": ["text", "workspace"],
            "artifacts": ["structured-answer"],
            "tasks": {
                "dock-check": [{
                    "check": "dock-check/dock",
                    "abilities": [2, 4]
                }]
            }
        });
        std::fs::write(
            ops_pack.path().join("operations.json"),
            serde_json::to_vec(&ops_world).unwrap(),
        )
        .unwrap();
        std::fs::write(
            ops_pack.path().join("capabilities.json"),
            serde_json::to_vec(&ops_caps).unwrap(),
        )
        .unwrap();
        assert_eq!(
            preflight(ops_pack.path(), &repo_worlds, &out, None).unwrap(),
            Driver::Operations
        );

        // Synthetic independent continuity pack (proactive scenario).
        let cont_pack = tempfile::tempdir().unwrap();
        let cont_world = serde_json::json!({
            "name": "cli-cont-heldout",
            "persona": {
                "name": "Continuity Tester",
                "email": "cont@cli-heldout.invalid",
                "timezone": "Asia/Shanghai"
            },
            "tasks": [{
                "kind": "proactive",
                "now": "2032-05-10T08:00:00+08:00",
                "id": "quiet-check",
                "prompt": "独立留出主动提醒测试：这周有哪些需要留意的事项？",
                "mails": [{
                    "uid": 1,
                    "message_id": "<1@cli-heldout.invalid>",
                    "from_name": "",
                    "from": "archive@cli-heldout.invalid",
                    "subject": "归档通知",
                    "date": "2032-05-09T10:00:00+08:00",
                    "body": "历史记录已归档，无需处理。"
                }],
                "events": [],
                "memories": [],
                "distractors": ["归档通知"],
                "expected": []
            }]
        });
        let cont_caps = serde_json::json!({
            "world": "cli-cont-heldout",
            "domain": "independent-cli-continuity-domain",
            "difficulty": ["broad-prompt", "distractors"],
            "inputs": ["text", "mail"],
            "artifacts": ["cited-reminders"],
            "tasks": {
                "quiet-check": [
                    { "check": "quiet-check/source coverage", "abilities": [11] },
                    { "check": "quiet-check/no distractor reminders", "abilities": [11] },
                    { "check": "quiet-check/response format", "abilities": [] }
                ]
            }
        });
        std::fs::write(
            cont_pack.path().join("continuity.json"),
            serde_json::to_vec(&cont_world).unwrap(),
        )
        .unwrap();
        std::fs::write(
            cont_pack.path().join("capabilities.json"),
            serde_json::to_vec(&cont_caps).unwrap(),
        )
        .unwrap();
        assert_eq!(
            preflight(cont_pack.path(), &repo_worlds, &out, None).unwrap(),
            Driver::Continuity
        );

        // Mixed pack (both continuity.json and operations.json) must be rejected.
        std::fs::write(cont_pack.path().join("operations.json"), "{}").unwrap();
        let err = preflight(cont_pack.path(), &repo_worlds, &out, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("只包含一种"), "{err}");

        // Synthetic independent probe pack (1x1 transparent PNG base64).
        let probe_pack = tempfile::tempdir().unwrap();
        let tiny_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        std::fs::write(probe_pack.path().join("sample.png.b64"), tiny_png_b64).unwrap();
        let probe_world = serde_json::json!({
            "name": "cli-probe-heldout",
            "tasks": [{
                "id": "read-sample",
                "prompt": "独立留出视觉测试：读取示例图中的站号字段。",
                "kind": "vision",
                "image": "sample.png.b64",
                "fields": {
                    "station_code": "ZX-9910"
                }
            }]
        });
        let probe_caps = serde_json::json!({
            "world": "cli-probe-heldout",
            "domain": "independent-cli-probe-domain",
            "difficulty": ["image-only"],
            "inputs": ["text", "image"],
            "artifacts": ["structured-answer"],
            "tasks": {
                "read-sample": [{
                    "check": "image field station_code",
                    "abilities": [4]
                }]
            }
        });
        std::fs::write(
            probe_pack.path().join("probe.json"),
            serde_json::to_vec(&probe_world).unwrap(),
        )
        .unwrap();
        std::fs::write(
            probe_pack.path().join("capabilities.json"),
            serde_json::to_vec(&probe_caps).unwrap(),
        )
        .unwrap();
        assert_eq!(
            preflight(probe_pack.path(), &repo_worlds, &out, None).unwrap(),
            Driver::Probe
        );
    }
}
