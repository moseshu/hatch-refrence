use super::*;

#[test]
fn second_acquire_fails_dead_owner_is_broken_and_drop_releases() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("daemon.pid");
    let lock = PidLock::acquire(&p).unwrap();
    assert_eq!(read_pid(&p), Some(std::process::id() as i32));
    // A live foreign owner (pid 1 always exists) blocks acquisition.
    drop(lock);
    assert!(!p.exists());
    std::fs::write(&p, "1\n").unwrap();
    assert!(PidLock::acquire(&p).is_err());
    // A dead owner is broken.
    std::fs::write(&p, "999999999\n").unwrap();
    let lock = PidLock::acquire(&p).unwrap();
    assert_eq!(read_pid(lock.path()), Some(std::process::id() as i32));
}

/// A live process can be frozen and resumed, and its owner is this
/// test process while it lives. The child is killed on every path
/// (a Drop guard: without it, a panic after the stop would leak a
/// stopped child holding the test runner's pipes open).
#[test]
fn stop_continue_and_owner_alive_on_a_real_process() {
    struct Guard(std::process::Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Guard(
        std::process::Command::new("sleep")
            .arg("60")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("sleep must exist for this test"),
    );
    let pid = child.0.id() as i32;
    // A state transition after a signal is not instant: the kernel
    // stops/continues the task asynchronously, so poll briefly
    // instead of asserting the state of a single read.
    let state_is = |want: &str| -> bool {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        let Ok(state) = state else { return false };
        let Some(after_comm) = state.rfind(')') else { return false };
        state[after_comm + 2..].split_whitespace().next() == Some(want)
    };
    let wait_state = |want: &str| {
        for _ in 0..100 {
            if state_is(want) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    };
    let wait_not_state = |want: &str| {
        for _ in 0..100 {
            if !state_is(want) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    };
    assert!(pid_alive(pid));
    assert_eq!(parent_pid(pid), Some(std::process::id() as i32));
    assert!(owner_alive(pid));
    assert!(stop_process(pid));
    assert!(wait_state("T"), "a stopped process reports state T");
    assert!(pid_alive(pid), "a stopped process is still alive");
    assert!(owner_alive(pid), "its owner is still this process");
    assert!(continue_process(pid));
    assert!(wait_not_state("T"), "a continued process leaves state T");
    let _ = child.0.kill();
    let _ = child.0.wait();
    assert!(!pid_alive(pid));
    assert!(!stop_process(pid));
    assert!(!continue_process(pid));
    assert_eq!(parent_pid(pid), None);
    assert!(!owner_alive(pid));
    assert!(!pid_alive(0) && !pid_alive(-1));
    assert!(!stop_process(0) && !continue_process(-1));
}

#[test]
fn orphaned_process_has_no_live_owner() {
    // The background job is a shell that redirects its own fds to
    // /dev/null and then stops *itself*: the stop is deterministic
    // (no `kill -STOP $!` race — stopping a freshly forked child
    // can land before it execs, leaving a stopped `sh` that still
    // holds the `output()` pipes open, so `output()` waits for an
    // EOF that never comes). The outer shell exits after 0.2s, so
    // the stopped job is reparented to pid 1: its owner is gone.
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg("sh -c 'exec >/dev/null 2>&1; kill -STOP $$; sleep 60' & pid=$!; echo $pid; sleep 0.2")
        .output()
        .expect("sh must exist for this test");
    let pid: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().expect("the helper prints the sleeper pid");
    assert!(pid_alive(pid), "the orphaned sleeper is still alive");
    assert_eq!(parent_pid(pid), Some(1), "an orphan is reparented to pid 1");
    assert!(!owner_alive(pid));
    // Clean up the sleeper we orphaned (it is stopped, so kill works).
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
    }
}
