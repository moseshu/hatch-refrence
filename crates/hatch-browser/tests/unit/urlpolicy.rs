use super::*;

#[test]
fn production_rules() {
    let p = UrlPolicy::new(false, vec!["*.blocked.example".into()], true);
    let nav = RequestKind::Navigation;
    for bad in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "chrome://settings",
        "http://127.0.0.1:8080/",
        "http://10.0.0.1/admin",
        "http://169.254.169.254/latest/meta-data",
        "http://[::1]/",
        "http://localhost/",
        "https://router.lan/",
        "https://user:pw@example.com/",
        "https://a.blocked.example/",
    ] {
        assert!(p.check(bad, nav).is_err(), "{bad} must be refused");
    }
    assert!(p.check("about:blank", nav).is_ok());
    assert!(p.check("data:text/html,hi", nav).is_err(), "no data: navigations");
    assert!(p.check("data:image/png;base64,AAAA", RequestKind::Subresource).is_ok());
    assert!(p.check("https://93.184.216.34/", nav).is_ok());
}

#[test]
fn proxied_hostname_skips_local_dns_but_rules_still_apply() {
    let p = UrlPolicy::new(false, vec!["*.blocked.example".into()], true);
    let nav = RequestKind::Navigation;
    // Public hostname: no local-DNS verdict when proxied (this is
    // what keeps fake-IP DNS from refusing every navigation).
    assert!(p.check("https://example.com/", nav).is_ok());
    // Hostname rules and literal IPs still apply when proxied.
    assert!(p.check("https://a.blocked.example/", nav).is_err());
    assert!(p.check("https://db.internal/", nav).is_err());
    assert!(p.check("http://10.0.0.1/admin", nav).is_err());
    assert!(p.check("http://169.254.169.254/", nav).is_err());
}

#[test]
fn loopback_only_when_allowed_and_never_private() {
    let p = UrlPolicy::new(true, vec![], false);
    let nav = RequestKind::Navigation;
    assert!(p.check("http://127.0.0.1:4567/article", nav).is_ok());
    assert!(p.check("http://localhost:4567/", nav).is_ok());
    assert!(p.check("http://10.0.0.1/admin", nav).is_err(), "private stays blocked");
    assert!(p.check("http://169.254.169.254/", nav).is_err());
}

#[test]
fn local_site_port_limits_navigation_and_subresources() {
    let mut p = UrlPolicy::new(true, vec![], true);
    p.local_site_port = Some(4567);
    for kind in [RequestKind::Navigation, RequestKind::Subresource] {
        assert!(p.check("http://127.0.0.1:4567/fair", kind).is_ok());
        for url in [
            "http://127.0.0.1:4568/",
            "https://127.0.0.1:4567/",
            "https://example.com:4567/",
        ] {
            assert!(p.check(url, kind).is_err(), "{url}");
        }
    }
}
