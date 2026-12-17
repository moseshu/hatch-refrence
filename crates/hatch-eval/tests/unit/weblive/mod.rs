use super::*;

#[test]
fn bundled_world_loads() {
    let w = WebWorld::load(&default_world_dir()).unwrap();
    assert!(WebWorld::is_web_world(&w.dir));
    assert_eq!(w.spec.tasks.len(), 6);
    assert_eq!(w.spec.checks.len(), 10);
    let pages = net::Fixtures::load(&w.fixtures_dir()).unwrap();
    // Every URL a LiveValue check reads must be served offline too.
    for c in &w.spec.checks {
        if let CheckSpec::LiveValue { url, .. } = &c.spec {
            assert!(pages.get(url).is_some(), "fixture missing for {url}");
        }
    }
}
