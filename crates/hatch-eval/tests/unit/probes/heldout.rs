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
