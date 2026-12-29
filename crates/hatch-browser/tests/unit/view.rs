use super::*;

#[test]
fn banners() {
    let mut v = PageView {
        session: "bs_1".into(),
        profile: "main".into(),
        status: Some(200),
        condition: PageCondition::Captcha("x".into()),
        snapshot: Snapshot { url: "http://x/".into(), title: "t".into(), ..Default::default() },
        blocked: vec!["http://10.0.0.1/ — 不允许".into()],
        dialogs: vec![],
        navigated: true,
        doubt: None,
    };
    let r = v.render();
    assert!(r.contains("[captcha]") && r.contains("hatch browser takeover bs_1") && r.contains("[policy_denied]"));
    assert!(v.needs_user());
    v.condition = PageCondition::Blocked("HTTP 403".into());
    let r = v.render();
    assert!(r.contains("不代表页面上没有") && !v.needs_user());
    assert!(r.contains("公开 API"), "{r}");
}
