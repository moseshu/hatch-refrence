use super::*;

#[test]
fn kinds_are_stable() {
    assert_eq!(Error::Denied("x".into()).kind(), "denied");
    assert_eq!(Error::Conflict("x".into()).kind(), "conflict");
    assert_eq!(Error::NotFound("x".into()).to_string(), "not found: x");
}

#[test]
fn non_io_variants_are_permanent() {
    for e in [
        Error::Invalid("x".into()),
        Error::Conflict("x".into()),
        Error::NotFound("x".into()),
        Error::Denied("x".into()),
        Error::SecretRejected("x".into()),
        Error::Storage("x".into()),
        Error::Model("503".into()),
        Error::Connector("x".into()),
        Error::Config("x".into()),
        Error::Sandbox("x".into()),
        Error::QuotaExceeded("x".into()),
        Error::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
    ] {
        assert!(!e.is_transient(), "{e:?} must be permanent");
        assert!(!e.is_cancelled());
    }
}

#[test]
fn cancelled_is_not_a_failure() {
    let e = Error::Cancelled("parent stopped".into());
    assert!(!e.is_transient());
    assert!(e.is_cancelled());
}

fn io(kind: std::io::ErrorKind) -> Error {
    Error::Io(std::io::Error::new(kind, "probe"))
}

#[test]
fn io_kind_matrix() {
    use std::io::ErrorKind;
    for kind in [
        ErrorKind::TimedOut,
        ErrorKind::Interrupted,
        ErrorKind::ConnectionRefused,
        ErrorKind::ConnectionReset,
        ErrorKind::ConnectionAborted,
        ErrorKind::BrokenPipe,
        ErrorKind::WouldBlock,
    ] {
        assert!(io(kind).is_transient(), "{kind:?} must be transient");
    }
    for kind in [
        ErrorKind::NotFound,
        ErrorKind::PermissionDenied,
        ErrorKind::InvalidInput,
        ErrorKind::AddrInUse,
        ErrorKind::AddrNotAvailable,
        ErrorKind::UnexpectedEof,
        ErrorKind::WriteZero,
        ErrorKind::Other,
    ] {
        assert!(!io(kind).is_transient(), "{kind:?} must be permanent");
    }
}

#[test]
fn raw_errno_wins_over_kind() {
    // ENOENT (2): a missing binary is permanent config, even though
    // the kind is NotFound — the case a kind-only check gets wrong.
    assert!(!Error::Io(std::io::Error::from_raw_os_error(2)).is_transient());
    // EACCES (13) / EINVAL (22): permanent.
    assert!(!Error::Io(std::io::Error::from_raw_os_error(13)).is_transient());
    assert!(!Error::Io(std::io::Error::from_raw_os_error(22)).is_transient());
    // ECONNREFUSED (111) / ETIMEDOUT (110) / ECONNRESET (104) /
    // EPIPE (32) / EAGAIN (11) / EINTR (4): transient.
    for code in [4, 11, 32, 101, 103, 104, 110, 111, 112, 113] {
        assert!(
            Error::Io(std::io::Error::from_raw_os_error(code)).is_transient(),
            "errno {code} must be transient"
        );
    }
    // Unknown errno defaults to permanent (fail closed).
    assert!(!Error::Io(std::io::Error::from_raw_os_error(99)).is_transient());
    assert!(!Error::Io(std::io::Error::from_raw_os_error(28)).is_transient());
}
