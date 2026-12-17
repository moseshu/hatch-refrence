use super::*;

#[test]
fn touch_and_importance() {
    let db = Db::open_in_memory().unwrap();
    let p = People::new(&db);
    let now = hatch_core::time::now();
    p.touch("Boss@Corp.com", "王总", &now).unwrap();
    p.touch("boss@corp.com", "someone else", &now).unwrap();
    let boss = p.get("BOSS@corp.com").unwrap().unwrap();
    assert_eq!(boss.name, "王总");
    assert_eq!(boss.interactions, 2);
    p.set_importance("boss@corp.com", Importance::Vip).unwrap();
    assert_eq!(p.importance_of("boss@corp.com").unwrap(), Importance::Vip);
    assert_eq!(p.importance_of("nobody@x.com").unwrap(), Importance::Normal);
    assert!(p.set_importance("nobody@x.com", Importance::Low).is_err());
    assert!(p.is_known("boss@corp.com").unwrap());
    p.upsert("a@b.com", "A", Importance::Low, "密码：hunter22").unwrap();
    assert!(!p.get("a@b.com").unwrap().unwrap().notes.contains("hunter22"));
    assert_eq!(p.list().unwrap()[0].email, "boss@corp.com");
    assert!(p.remove("a@b.com").unwrap());
}
