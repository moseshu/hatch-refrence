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
