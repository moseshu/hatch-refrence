use super::*;
use crate::continuity::run_world;
use hatch_llm::scripted::FnModel;
use hatch_llm::{LlmError, Router};
use serde_json::Value;
use std::sync::Arc;

fn repo_worlds() -> std::path::PathBuf {
    crate::world::default_world_dir()
        .parent()
        .unwrap()
        .to_owned()
}

#[test]
fn all_public_continuity_worlds_match_heldout_target_rules() {
    let repo = repo_worlds();
    for name in [
        "long-horizon",
        "long-horizon-v2",
        "proactive-reminders",
        "proactive-reminders-v2",
        "external-coordination",
    ] {
        let dir = repo.join(name);
        let world = ContinuityWorld::load(&dir).unwrap();
        let metadata = Metadata::load(&dir).unwrap().unwrap();
        let problems = world.target_problems(&metadata);
        assert!(problems.is_empty(), "{name}: {problems:?}");
    }
}

#[test]
fn continuity_packs_check_independence_and_match_runtime_targets() {
    let repo = repo_worlds();
    let public = repo.join("proactive-reminders-v2");
    let pack = tempfile::tempdir().unwrap();
    let source = |name| -> Value {
        serde_json::from_slice(&std::fs::read(public.join(name)).unwrap()).unwrap()
    };
    let mut world = source("continuity.json");
    let mut metadata = source("capabilities.json");
    let save = |world: &Value, metadata: &Value| {
        for (name, data) in [("continuity.json", world), ("capabilities.json", metadata)] {
            std::fs::write(pack.path().join(name), serde_json::to_vec(data).unwrap()).unwrap();
        }
        ContinuityWorld::load(pack.path())
            .unwrap()
            .heldout_problems(&repo)
    };

    let copied = save(&world, &metadata).join(" ");
    assert!(copied.contains("共用了"));

    let scrubbed = world
        .to_string()
        .replace("songxi.example", "heldout-pottery.invalid");
    world = serde_json::from_str(&scrubbed).unwrap();
    let reused = save(&world, &metadata).join(" ");
    assert!(reused.contains("复用了开发集领域"));
    assert!(reused.contains("连续性请求与开发集重复"));

    world["tasks"][0]["prompt"] = "独立测试：这周有哪些需要提醒的事项？".into();
    world["tasks"][1]["prompt"] = "独立测试：这周还有其他需要处理的安排吗？".into();
    metadata["domain"] = "example-independent-continuity-domain".into();
    assert_eq!(save(&world, &metadata), Vec::<String>::new());

    metadata["tasks"]["actionable"][0]["abilities"] = serde_json::json!([4]);
    assert!(save(&world, &metadata).join(" ").contains("能力归属不完整"));

    metadata["tasks"]["actionable"][0]["abilities"] = serde_json::json!([11]);
    metadata["tasks"]["actionable"][0]["check"] = "private invalid check".into();
    let problems = save(&world, &metadata).join(" ");
    assert!(problems.contains("目标 1 的实测检查或能力归属不完整"));
    assert!(!problems.contains("private invalid check"));
}

#[test]
fn provider_interruption_marks_continuity_report_interrupted() {
    let dir = repo_worlds().join("proactive-reminders-v2");
    let world = ContinuityWorld::load(&dir).unwrap();
    let router = Router::single(Arc::new(FnModel::new("broken", |_| {
        Err(LlmError::permanent("provider down"))
    })));
    let report = run_world(&world, Some(&router)).unwrap();
    assert!(report.model_interrupted());
}
