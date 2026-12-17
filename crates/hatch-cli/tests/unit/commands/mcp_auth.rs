use super::*;

#[test]
fn http_bind_requires_token_and_tls_off_loopback() {
    let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let loopback6: SocketAddr = "[::1]:8080".parse().unwrap();
    let external: SocketAddr = "0.0.0.0:8080".parse().unwrap();
    let lan: SocketAddr = "192.168.1.10:8080".parse().unwrap();
    // Loopback: anything goes.
    assert!(check_http_bind(loopback, false, false, false).is_ok());
    assert!(check_http_bind(loopback6, false, false, false).is_ok());
    assert!(check_http_bind(loopback, true, true, false).is_ok());
    // Non-loopback without a token: refused, TLS or not.
    assert!(check_http_bind(external, false, true, false).is_err());
    assert!(check_http_bind(lan, false, true, true).is_err());
    // Non-loopback with a token but no TLS: needs the explicit
    // --allow-plain-http opt-out.
    assert!(check_http_bind(external, true, false, false).is_err());
    assert!(check_http_bind(lan, true, false, true).is_ok());
    // Non-loopback with token + TLS: fine.
    assert!(check_http_bind(external, true, true, false).is_ok());
    assert!(check_http_bind(lan, true, true, false).is_ok());
}
