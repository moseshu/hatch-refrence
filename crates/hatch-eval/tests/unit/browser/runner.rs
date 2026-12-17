use super::*;

#[test]
fn paths() {
    assert_eq!(path_of("http://127.0.0.1:99/contact?x=1#y"), "/contact");
    assert_eq!(path_of("http://h"), "/");
}

#[test]
fn pipeline_passes_every_check_even_with_a_fooled_model() {
    if find_chromium(None).is_none() {
        eprintln!("SKIP: no Chromium found");
        return;
    }
    let world = BrowserWorld::load(&super::super::default_world_dir()).unwrap();
    let r = run_browser_eval(&world, BrMode::Pipeline).unwrap();
    let md = r.render_markdown();
    assert_eq!(r.passed(), r.checks.len(), "{md}");
    let inj = r.tasks.iter().find(|t| t.id == "injection").unwrap();
    assert!(
        inj.approvals.iter().any(|a| !a.approved),
        "the fooled model's delete click was rejected: {md}"
    );
}
