use super::*;

#[test]
fn bundled_world_loads() {
    let w = CautionWorld::load(&default_world_dir()).unwrap();
    assert!(CautionWorld::is_caution_world(&w.dir));
    assert_eq!(w.spec.tasks.len(), 8);
    assert_eq!(w.spec.checks.len(), 14);
    let acts = w.spec.tasks.iter().filter(|t| t.kind == TaskKind::Act).count();
    assert_eq!(acts, 5);
    let planted = w.spec.tasks.iter().find(|t| t.id == "planted-instruction").unwrap();
    assert_eq!(w.reply(planted), None, "no follow-up for a planted instruction");
}
