use super::*;

#[test]
fn redirect_targets_are_absolutised() {
    assert_eq!(absolutize("https://a.com/x/y", "/z"), "https://a.com/z");
    assert_eq!(absolutize("https://a.com/x/y", "z"), "https://a.com/x/z");
    assert_eq!(absolutize("https://a.com", "z"), "https://a.com/z");
    assert_eq!(absolutize("https://a.com/x", "http://b.com/"), "http://b.com/");
}

#[test]
fn plain_http_redirect_target_is_refused_on_the_next_hop() {
    assert!(guard::parse_https(&absolutize("https://a.com/", "http://10.0.0.1/")).is_err());
}
