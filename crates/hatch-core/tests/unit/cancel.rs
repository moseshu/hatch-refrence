use super::*;

#[test]
fn parent_cancels_children_but_not_the_reverse() {
    let root = CancelToken::new();
    let a = root.child();
    let b = root.child();
    let a1 = a.child();
    a.cancel("stop a");
    assert!(a.is_cancelled() && a1.is_cancelled());
    assert!(!root.is_cancelled() && !b.is_cancelled());
    assert_eq!(a1.reason().as_deref(), Some("stop a"));
    root.cancel("Ctrl-C");
    root.cancel("ignored second reason");
    assert!(b.is_cancelled());
    assert_eq!(b.reason().as_deref(), Some("Ctrl-C"));
    assert_eq!(root.reason().as_deref(), Some("Ctrl-C"));
    assert!(matches!(b.check(), Err(Error::Cancelled(r)) if r == "Ctrl-C"));
    assert!(CancelToken::new().check().is_ok());
}

#[test]
fn sleep_wakes_on_cancel_from_another_thread() {
    let t = CancelToken::new();
    let t2 = t.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        t2.cancel("x");
    });
    let started = std::time::Instant::now();
    assert!(t.sleep(Duration::from_secs(5)));
    assert!(started.elapsed() < Duration::from_secs(2));
    h.join().unwrap();
}
