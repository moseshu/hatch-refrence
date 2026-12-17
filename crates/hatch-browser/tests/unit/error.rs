use super::*;

#[test]
fn categories_are_distinct_and_honest() {
    let all = [
        BrowserError::Network("x".into()),
        BrowserError::Blocked("x".into()),
        BrowserError::LoginRequired("x".into()),
        BrowserError::Captcha("x".into()),
        BrowserError::ElementNotFound("x".into()),
        BrowserError::NoSuchOption { wanted: "拉萨".into(), available: vec!["北京".into(), "上海".into()] },
        BrowserError::Timeout("x".into()),
        BrowserError::Cancelled,
        BrowserError::PolicyDenied("x".into()),
        BrowserError::SessionUnavailable("x".into()),
        BrowserError::Unavailable("x".into()),
        BrowserError::Protocol("x".into()),
    ];
    let mut cats: Vec<&str> = all.iter().map(BrowserError::category).collect();
    cats.sort();
    cats.dedup();
    assert_eq!(cats.len(), all.len());
    assert!(all[0].to_string().contains("不代表页面上没有"));
    assert!(all[5].to_string().contains("北京、上海"));
    assert!(matches!(hatch_core::Error::from(BrowserError::Cancelled), hatch_core::Error::Cancelled(_)));
}
