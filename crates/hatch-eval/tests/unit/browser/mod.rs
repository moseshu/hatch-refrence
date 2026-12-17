use super::*;

#[test]
fn bundled_world_loads() {
    let w = BrowserWorld::load(&default_world_dir()).unwrap();
    assert_eq!(w.tasks.len(), 9);
    assert!(BrowserWorld::is_browser_world(&default_world_dir()));
    assert!(!BrowserWorld::is_browser_world(
        &default_world_dir().join("../zh-office")
    ));
    assert!(w.expectations.never_posted.contains(&"/pay".to_string()));
}
