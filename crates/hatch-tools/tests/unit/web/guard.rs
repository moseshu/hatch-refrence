use super::*;

#[test]
fn url_rules() {
    assert_eq!(parse_https("https://Example.com/a?b").unwrap(), Target { host: "example.com".into(), port: 443 });
    assert_eq!(parse_https("https://[::1]:8443/").unwrap().port, 8443);
    assert!(parse_https("http://example.com").is_err());
    assert!(parse_https("file:///etc/passwd").is_err());
    assert!(parse_https("https://user:pw@example.com/").is_err());
}

#[test]
fn private_destinations_are_refused() {
    for bad in ["https://127.0.0.1/", "https://10.1.2.3/", "https://169.254.169.254/latest", "https://[::1]/", "https://[fd00::1]/", "https://100.64.0.1/", "https://localhost/", "https://db.internal/", "https://[::ffff:192.168.1.1]/"] {
        let t = parse_https(bad).unwrap();
        assert!(check_destination(&t, true).is_err(), "{bad} should be refused");
    }
    let ok = parse_https("https://93.184.216.34/").unwrap();
    assert!(check_destination(&ok, false).is_ok());
}

#[test]
fn proxied_hostname_skips_local_dns_but_literal_ip_still_checked() {
    // Behind a proxy the local resolver is never used to connect,
    // so a public hostname goes ViaProxy without a DNS verdict —
    // this is what keeps fake-IP DNS (every name → 198.18.x.x)
    // from refusing all fetches.
    let t = parse_https("https://example.com/").unwrap();
    assert_eq!(check_destination(&t, true).unwrap(), Checked::ViaProxy);
    // Hostname rules still apply when proxied.
    let t = parse_https("https://db.internal/").unwrap();
    assert!(check_destination(&t, true).is_err());
    // A literal private IP is still refused when proxied.
    let t = parse_https("https://10.1.2.3/").unwrap();
    assert!(check_destination(&t, true).is_err());
}
