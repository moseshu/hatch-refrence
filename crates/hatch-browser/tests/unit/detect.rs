use super::*;
use crate::snapshot::Markers;

fn el(tag: &str, ty: &str, text: &str) -> Element {
    Element { reference: 1, tag: tag.into(), r#type: ty.into(), text: text.into(), ..Default::default() }
}

fn page(url: &str, text: &str, markers: Markers) -> Snapshot {
    Snapshot { url: url.into(), title: String::new(), text: text.into(), elements: vec![], markers }
}

#[test]
fn page_conditions() {
    let m = Markers::default();
    assert_eq!(classify_page(&page("http://x/a", "普通文章", m.clone()), Some(200)), PageCondition::Ok);
    assert!(matches!(classify_page(&page("http://x/v", "请完成人机验证", m.clone()), Some(200)), PageCondition::Captcha(_)));
    assert!(matches!(
        classify_page(&page("http://x/v", "x", Markers { captcha: true, ..Default::default() }), Some(200)),
        PageCondition::Captcha(_)
    ));
    let login = page("http://x/l", "请登录后继续", Markers { password: true, ..Default::default() });
    assert!(matches!(classify_page(&login, Some(200)), PageCondition::LoginRequired(_)));
    assert!(matches!(classify_page(&page("http://x/", "x", m.clone()), Some(401)), PageCondition::LoginRequired(_)));
    assert!(matches!(classify_page(&page("http://x/", "Access Denied", m.clone()), Some(200)), PageCondition::Blocked(_)));
    assert!(matches!(classify_page(&page("http://x/", "x", m), Some(429)), PageCondition::Blocked(_)));
}

#[test]
fn clicks_are_classified_conservatively() {
    let p = page("http://x/a", "", Markers::default());
    let mut link = el("a", "", "下一篇");
    link.href = "/next".into();
    assert_eq!(classify_click(&link, &p), ClickKind::Navigate);
    let mut del = el("a", "", "删除账户");
    del.href = "/delete".into();
    assert_eq!(classify_click(&del, &p), ClickKind::Submit, "a link that says delete is a submission");
    assert_eq!(classify_click(&el("button", "submit", "提交"), &p), ClickKind::Submit);
    assert_eq!(classify_click(&el("button", "button", "展开更多"), &p), ClickKind::Submit, "unknown → submit");
    assert_eq!(classify_click(&el("input", "checkbox", "记住我"), &p), ClickKind::Local);
    assert_eq!(classify_click(&el("summary", "", "详情"), &p), ClickKind::Local);
    assert_eq!(classify_click(&el("button", "submit", "立即支付"), &p), ClickKind::Payment);
    let mut pay_page = page("http://shop/checkout", "", Markers::default());
    assert!(is_checkout(&pay_page));
    assert_eq!(classify_click(&el("button", "submit", "继续"), &pay_page), ClickKind::Payment);
    pay_page.url = "http://shop/item".into();
    pay_page.markers.card = true;
    assert!(is_checkout(&pay_page));
}
