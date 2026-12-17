use super::*;

#[test]
fn addresses() {
    for bad in ["127.0.0.1", "10.1.2.3", "169.254.169.254", "::1", "fd00::1", "100.64.0.1", "::ffff:192.168.1.1", "0.0.0.0"] {
        assert!(ip_blocked(bad.parse().unwrap()), "{bad}");
    }
    assert!(!ip_blocked("93.184.216.34".parse().unwrap()));
    assert!(ip_is_loopback("127.0.0.2".parse().unwrap()));
    assert!(!ip_is_loopback("10.0.0.1".parse().unwrap()));
    assert!(host_blocked("db.internal") && host_blocked("LOCALHOST.") && host_blocked("[::1]") && host_blocked("10.0.0.1"));
    assert!(!host_blocked("example.com"));
}

#[test]
fn urls() {
    let p = parse_http_url("HTTP://User:pw@Example.COM:8080/x?y").unwrap();
    assert_eq!((p.scheme.as_str(), p.host.as_str(), p.port, p.has_credentials), ("http", "example.com", 8080, true));
    assert_eq!(parse_http_url("https://[::1]/").unwrap().host, "::1");
    assert_eq!(parse_http_url("https://a.com").unwrap().port, 443);
    assert!(parse_http_url("file:///etc/passwd").is_none());
    assert!(parse_http_url("javascript:alert(1)").is_none());
    assert!(parse_http_url("https://a.com:99999/").is_none());
}
