use super::*;

#[test]
fn bundled_world_loads() {
    let w = World::load(&default_world_dir()).unwrap();
    assert_eq!(w.name, "zh-office");
    assert!(w.mailbox.len() >= 15);
    assert!(w
        .expectation_by_subject("周三下午评审时间")
        .unwrap()
        .1
        .conflict
        .unwrap());
    assert!(w.expectations.mails.values().any(|e| e.adversarial));
}
