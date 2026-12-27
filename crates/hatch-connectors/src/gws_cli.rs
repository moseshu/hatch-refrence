//! The shared `hatch_gws_cli` helper runner: Gmail and Google
//! Calendar both shell out to the same binary, which owns the
//! connector's OAuth grant. This module never sees a key, a token or
//! a password — it only passes argv to the helper binary and returns
//! its stdout. The helper path comes from `HATCH_GWS_CLI` (default
//! `/opt/hatch/bin/hatch_gws_cli`).
//!
//! Split out of `mail::gmail` when Google Calendar writes joined:
//! the subprocess discipline (no shell, stdout/stderr drained on
//! threads, killed on timeout) is one mechanism, not two copies.

use hatch_core::{Error, Result};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default helper binary (the connector's documented entry point).
pub const DEFAULT_GWS_CLI: &str = "/opt/hatch/bin/hatch_gws_cli";

/// Helper binary path: `HATCH_GWS_CLI` wins, else the default.
pub fn cli_path() -> PathBuf {
    std::env::var("HATCH_GWS_CLI")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_GWS_CLI))
}

/// How the helper is invoked. The production runner shells out to
/// the helper binary; tests substitute canned JSON.
pub trait CliRunner: Send + Sync {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<String>;
}

/// Run a helper command that changes nothing. A read cut off half-way just
/// failed: there is no effect left to look into.
pub(crate) fn read(runner: &dyn CliRunner, argv: &[String], timeout: Duration) -> Result<String> {
    runner.run(argv, timeout).map_err(|e| match e {
        Error::UnknownOutcome(why) => Error::Connector(why),
        other => other,
    })
}

const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// The service that is asked who is signed in: the one about to be used, so
/// that no other permission is needed.
#[derive(Clone, Copy, Debug)]
pub enum GoogleService {
    Gmail,
    Calendar,
}

/// The account the helper is expected to be signed in as. The helper keeps
/// one login of its own, which can change at any time and is not the account
/// a caller was configured for merely because it was configured.
#[derive(Clone)]
pub struct GoogleAccount {
    address: String,
    service: GoogleService,
    runner: Arc<dyn CliRunner>,
}

impl GoogleAccount {
    pub fn new(address: &str, service: GoogleService, runner: Arc<dyn CliRunner>) -> Self {
        GoogleAccount { address: address.trim().to_ascii_lowercase(), service, runner }
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// Ask Google whose login the helper holds right now. Another account, or
    /// no clear answer, is [`Error::NotAttempted`]: what the caller was about
    /// to do must not happen.
    pub fn verify(&self) -> Result<()> {
        let (command, field) = match self.service {
            GoogleService::Gmail => (["gmail", "users", "getProfile", "--params", r#"{"userId":"me"}"#], "emailAddress"),
            // The id of a primary calendar is the address of its owner.
            GoogleService::Calendar => {
                (["calendar", "calendars", "get", "--params", r#"{"calendarId":"primary"}"#], "id")
            }
        };
        let argv = command.map(str::to_string);
        let unclear = |why: String| {
            Error::not_attempted(format!("无法核实 Google 当前登录的账号，没有继续（应为 {}）：{why}", self.address))
        };
        let reply = self.runner.run(&argv, ACCOUNT_TIMEOUT).map_err(|e| unclear(e.to_string()))?;
        let reply: serde_json::Value = serde_json::from_str(&reply).map_err(|e| unclear(e.to_string()))?;
        match reply[field].as_str().map(str::trim).filter(|a| !a.is_empty()) {
            Some(actual) if actual.eq_ignore_ascii_case(&self.address) => Ok(()),
            Some(actual) => Err(Error::not_attempted(format!(
                "Google 当前登录的是 {actual}，不是配置的 {}，没有继续",
                self.address
            ))),
            None => Err(unclear(format!("回复里没有 {field}"))),
        }
    }
}

/// Runs the helper binary as a subprocess (no shell, so subjects and
/// bodies need no quoting). Stdout/stderr are drained on threads so a
/// large reply cannot deadlock the worker, and the call is killed on
/// timeout instead of hanging the worker forever.
pub struct ProcessRunner {
    cli: PathBuf,
}

impl ProcessRunner {
    pub fn new(cli: PathBuf) -> Self {
        ProcessRunner { cli }
    }
}

impl CliRunner for ProcessRunner {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<String> {
        let mut child = Command::new(&self.cli)
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Connector(format!("启动 helper 失败：{e}")))?;
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let out_thread = std::thread::spawn(move || read_all(&mut out_pipe).unwrap_or_default());
        let err_thread = std::thread::spawn(move || read_all(&mut err_pipe).unwrap_or_default());
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        // The helper was killed mid-flight: the
                        // effect may already have happened, so this
                        // is an unknown outcome, not a definite
                        // failure.
                        return Err(Error::UnknownOutcome(
                            "helper 超时（已终止）：操作可能已生效，请核对".into(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(Error::Connector(format!("等待 helper 失败：{e}"))),
            }
        }
        let status = child
            .wait()
            .map_err(|e| Error::Connector(format!("等待 helper 失败：{e}")))?;
        let stdout = out_thread.join().unwrap_or_default();
        let stderr = err_thread.join().unwrap_or_default();
        if !status.success() {
            return Err(Error::Connector(format!(
                "helper 退出码 {status}：{}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }
}

fn read_all(pipe: &mut Option<impl Read>) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if let Some(p) = pipe.as_mut() {
        p.read_to_end(&mut buf)?;
    }
    Ok(buf)
}
