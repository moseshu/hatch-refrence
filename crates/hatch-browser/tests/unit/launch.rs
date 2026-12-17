use super::*;

#[test]
fn proxy_userinfo_is_stripped_for_chromium() {
    assert_eq!(strip_proxy_userinfo("http://user:pass@proxy.example:3128"), "http://proxy.example:3128");
    assert_eq!(strip_proxy_userinfo("socks5://u@127.0.0.1:1080"), "socks5://127.0.0.1:1080");
    assert_eq!(strip_proxy_userinfo("http://proxy.example:3128"), "http://proxy.example:3128");
    assert_eq!(strip_proxy_userinfo("proxy.example:3128"), "proxy.example:3128");
}

#[test]
fn args_are_isolated_and_safe_by_default() {
    let cfg = BrowserConfig::new(Path::new("/tmp/hb"));
    let a = chromium_args(&cfg, Path::new("/tmp/hb/browser/profiles/main"), true, "about:blank");
    assert!(a.iter().any(|x| x == "--user-data-dir=/tmp/hb/browser/profiles/main/data"));
    assert!(a.iter().any(|x| x == "--remote-debugging-address=127.0.0.1"));
    assert!(!a.iter().any(|x| x.contains("ignore-certificate-errors")), "production never ignores TLS errors");
    assert_eq!(a.last().unwrap(), "about:blank");
    assert!(running_endpoint(&cfg, "main").is_none());
}
