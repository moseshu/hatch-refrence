//! Single-instance lock: a pid file created with `O_EXCL`.
//!
//! A pid file left behind by a process that no longer exists is broken and
//! replaced; a live owner makes [`PidLock::acquire`] fail. The file is removed
//! when the lock is dropped (only if it still holds our pid).

use hatch_core::{Error, Result};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct PidLock {
    path: PathBuf,
    pid: u32,
}

/// Whether a process with this pid exists (`kill(pid, 0)`).
pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs only the existence/permission check.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Freeze a process in place (`SIGSTOP`): it stops executing at once
/// and keeps all of its state (memory, open files, sockets). A stopped
/// process is still alive — [`pid_alive`] stays true — and resumes with
/// [`continue_process`]. This is the D5 pause mechanism for sub-agent
/// children: freezing the agent loop loses nothing, unlike killing it.
/// Only the process itself stops, not any grandchildren it spawned
/// (a child is not put in its own process group — the same granularity
/// as today's kill on cancel/timeout).
pub fn stop_process(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: SIGSTOP to a pid we own (a child we spawned).
    unsafe { libc::kill(pid, libc::SIGSTOP) == 0 }
}

/// Resume a process frozen by [`stop_process`] (`SIGCONT`).
pub fn continue_process(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: SIGCONT to a pid we own (a child we spawned).
    unsafe { libc::kill(pid, libc::SIGCONT) == 0 }
}

/// Kill a process (`SIGKILL`): it dies at once, even if it was
/// stopped by [`stop_process`]. Best-effort: false when the pid is
/// gone or cannot be signalled.
pub fn kill_process(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: SIGKILL to a pid we own (a child we spawned, or a
    // stopped orphan of a dead owner being reaped by reconciliation).
    unsafe { libc::kill(pid, libc::SIGKILL) == 0 }
}

/// The parent pid of a process, from `/proc/<pid>/stat` field 4 (after
/// the comm in parentheses, which may itself contain spaces). `None`
/// when the process is gone or `/proc` is unavailable.
pub fn parent_pid(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rfind(')')?;
    let fields: Vec<&str> = stat[after_comm + 2..].split_whitespace().collect();
    // fields[0] is state (field 3); fields[1] is ppid (field 4).
    fields.get(1)?.parse().ok()
}

/// Whether a process's owner is still alive: its parent pid exists,
/// is not pid 1 (reparented to init = the owner died), and answers to
/// signal 0. Used by sub-agent reconciliation for paused runs: a
/// stopped child cannot watch its socket, so a dead owner leaves a
/// frozen orphan that only this check can spot.
pub fn owner_alive(pid: i32) -> bool {
    match parent_pid(pid) {
        Some(ppid) if ppid > 1 => pid_alive(ppid),
        _ => false,
    }
}

pub fn read_pid(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl PidLock {
    pub fn acquire(path: &Path) -> Result<PidLock> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let pid = std::process::id();
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut f) => {
                    writeln!(f, "{pid}")?;
                    f.sync_all()?;
                    return Ok(PidLock { path: path.to_path_buf(), pid });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match read_pid(path) {
                    Some(other) if other as u32 != pid && pid_alive(other) => {
                        return Err(Error::Invalid(format!("daemon 已在运行（pid {other}，锁文件 {}）", path.display())));
                    }
                    // Dead owner, our own stale file, or garbage: break the lock.
                    _ => std::fs::remove_file(path)?,
                },
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::Invalid(format!("无法获取锁 {}", path.display())))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        if read_pid(&self.path) == Some(self.pid as i32) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/lock.rs"]
mod tests;
