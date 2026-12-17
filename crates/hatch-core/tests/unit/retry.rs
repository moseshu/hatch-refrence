use super::*;
use crate::Error;

fn timed_out() -> Error {
    Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "probe"))
}

fn is_transient(e: &Error) -> bool {
    e.is_transient()
}

#[test]
fn success_first_try_is_one_attempt() {
    let (r, n) = retry_transient(|| Ok::<_, Error>(7), is_transient, Duration::ZERO);
    assert_eq!((r.unwrap(), n), (7, 1));
}

#[test]
fn transient_failure_retried_up_to_three_then_reported() {
    let mut calls = 0;
    let (r, n) = retry_transient(
        || {
            calls += 1;
            Err::<(), _>(timed_out())
        },
        is_transient,
        Duration::ZERO,
    );
    assert!(r.is_err());
    assert_eq!((calls, n), (3, 3));
}

#[test]
fn transient_then_success_stops_early() {
    let mut calls = 0;
    let (r, n) = retry_transient(
        || {
            calls += 1;
            if calls < 2 {
                Err::<(), _>(timed_out())
            } else {
                Ok(())
            }
        },
        is_transient,
        Duration::ZERO,
    );
    assert!(r.is_ok());
    assert_eq!((calls, n), (2, 2));
}

#[test]
fn permanent_failure_is_one_attempt() {
    let mut calls = 0;
    let (r, n) = retry_transient(
        || {
            calls += 1;
            Err::<(), _>(Error::Config("bad mode".into()))
        },
        is_transient,
        Duration::ZERO,
    );
    assert!(r.is_err());
    assert_eq!((calls, n), (1, 1));
}

#[test]
fn cancelled_is_never_retried() {
    let mut calls = 0;
    let (r, n) = retry_transient(
        || {
            calls += 1;
            Err::<(), _>(Error::Cancelled("stop".into()))
        },
        is_transient,
        Duration::ZERO,
    );
    assert!(r.is_err());
    assert_eq!((calls, n), (1, 1));
}
