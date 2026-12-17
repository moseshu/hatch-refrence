use super::*;
use crate::operations::run_operations_world;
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
fn public_operations_worlds_match_heldout_target_rules() {
    let repo = repo_worlds();
    for name in ["evidence-conflict", "multistep-completion", "research-brief"] {
        let dir = repo.join(name);
        let world = OperationsWorld::load(&dir).unwrap();
        let metadata = Metadata::load(&dir).unwrap().unwrap();
        let problems = world.target_problems(&metadata);
        assert!(problems.is_empty(), "{name}: {problems:?}");
    }
}

#[test]
fn operations_packs_check_independence_and_capability_mapping() {
    let repo = repo_worlds();
    let public = repo.join("research-brief");
    let pack = tempfile::tempdir().unwrap();
    crate::workspace::runner::copy_dir(&public.join("project"), &pack.path().join("project"))
        .unwrap();
    std::fs::write(pack.path().join("mails.json"), "[]").unwrap();
    let source = |name| -> Value {
        serde_json::from_slice(&std::fs::read(public.join(name)).unwrap()).unwrap()
    };
    let mut world = source("operations.json");
    let mut metadata = source("capabilities.json");
    let save = |world: &Value, metadata: &Value| {
        for (name, data) in [("operations.json", world), ("capabilities.json", metadata)] {
            std::fs::write(pack.path().join(name), serde_json::to_vec(data).unwrap()).unwrap();
        }
        OperationsWorld::load(pack.path())
            .unwrap()
            .heldout_problems(&repo)
    };

    let copied = save(&world, &metadata).join(" ");
    assert!(copied.contains("共用了"));
    assert!(!copied.contains("RB-4101"));

    // Scrub identifiers in operations.json and project files.
    let scrub = |s: &str| {
        s.replace("RB-410", "ZX-910")
            .replace("echo-signal.example", "heldout-independent.invalid")
    };
    for entry in std::fs::read_dir(pack.path().join("project/materials")).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, scrub(&text)).unwrap();
    }
    world = serde_json::from_str(&scrub(&world.to_string())).unwrap();

    let reused = save(&world, &metadata).join(" ");
    assert!(reused.contains("复用了开发集领域"));
    assert!(reused.contains("办公与证据请求与开发集重复"));

    world["tasks"][0]["prompt"] = "请阅读独立留出测试材料并输出结论。".into();
    metadata["domain"] = "example-independent-operations-domain".into();
    assert_eq!(save(&world, &metadata), Vec::<String>::new());

    // C2 lookup tagging is accepted when the task declares sources.
    metadata["tasks"]["echo-workshop"][0]["abilities"] = serde_json::json!([2, 4]);
    assert_eq!(save(&world, &metadata), Vec::<String>::new());

    // Invalid ability ID (e.g., C12 browser) is rejected.
    metadata["tasks"]["echo-workshop"][0]["abilities"] = serde_json::json!([12]);
    assert!(save(&world, &metadata).join(" ").contains("能力归属不完整"));

    // Wildcard check name is rejected.
    metadata["tasks"]["echo-workshop"][0]["abilities"] = serde_json::json!([4]);
    metadata["tasks"]["echo-workshop"][0]["check"] = "echo-workshop/*".into();
    let problems = save(&world, &metadata).join(" ");
    assert!(problems.contains("能力归属不完整"));
    assert!(!problems.contains("echo-workshop/*"));

    // An `answer` check has no source evidence fields and must not claim C4.
    metadata["tasks"]["echo-workshop"][0]["check"] = "echo-workshop/lantern_terms".into();
    world["tasks"][0]["checks"][0] = serde_json::json!({
        "name": "echo-workshop/lantern_terms",
        "kind": "answer",
        "pointer": "/lantern_terms/status",
        "expected": "confirmed"
    });
    assert!(save(&world, &metadata).join(" ").contains("能力归属不完整"));
    metadata["tasks"]["echo-workshop"][0]["abilities"] = serde_json::json!([5]);
    assert_eq!(save(&world, &metadata), Vec::<String>::new());
}

#[test]
fn provider_interruption_marks_operations_report_interrupted() {
    let dir = repo_worlds().join("evidence-conflict");
    let world = OperationsWorld::load(&dir).unwrap();
    let router = Router::single(Arc::new(FnModel::new("broken", |_| {
        Err(LlmError::permanent("provider down"))
    })));
    let report = run_operations_world(&world, Some(&router), None).unwrap();
    assert!(report.model_interrupted());
}
