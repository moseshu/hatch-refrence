//! The connectors a task can run through, and what each acts on.
//!
//! The rule that work stays with the identity it was begun as is in
//! [`super::task_identity`]. Here are the identities themselves, how the
//! task records them ([`record`]), and how an approved mail leaves
//! ([`mail_route`]). An approval is executed later, possibly by another
//! process, from what the task records.

use super::task_driver::is_fixture_run;
use super::task_gmail::GmailRun;
use super::task_identity::{refuse_open_work, Identity};
use super::task_run_params::RunParams;
use hatch_connectors::mail::gmail::{GmailConfig, GmailSender};
use hatch_connectors::MailSender;
use hatch_core::time::Timestamp;
use hatch_core::Result;
use hatch_eval::World;
use hatch_store::Db;
use hatch_tasks::{Task, TaskStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A Gmail account, by its address.
const GMAIL: &str = "gmail";
/// A fixture world, by its directory: nothing leaves this machine.
const FIXTURE: &str = "fixture";
/// No source of its own: a chat task that acts through the server's
/// configured executors.
const SERVER: &str = "server";

/// One mailbox whatever the case it is written in.
pub(crate) fn gmail(address: &str) -> Identity {
    Identity::new(GMAIL, &address.to_ascii_lowercase())
}

pub(crate) fn fixture(dir: &Path) -> Identity {
    let dir = dir.canonicalize().unwrap_or_else(|_| absolute(dir));
    Identity::new(FIXTURE, &dir.to_string_lossy())
}

pub(crate) fn server() -> Identity {
    Identity::new(SERVER, "")
}

/// What a run works as. `address` is the account of a Gmail run.
pub(crate) fn of_run(source: &str, world_dir: Option<&Path>, address: &str) -> Identity {
    match (source, world_dir) {
        (GMAIL, _) => gmail(address),
        (_, Some(dir)) => fixture(dir),
        (_, None) => server(),
    }
}

/// What the task records. One that has not run yet, or ran before
/// identities were recorded, has only its source and parameters to say.
pub(crate) fn recorded(task: &Task, params: Option<&RunParams>) -> Option<Identity> {
    if let Some(identity) = Identity::parse(&task.run_identity) {
        return Some(identity);
    }
    let source = match (task.source.as_str(), params) {
        ("", None) => return None,
        ("", Some(p)) => p.source.as_str(),
        (s, _) => s,
    };
    Some(match (source, params) {
        (GMAIL, p) => {
            let of_gmail = p.filter(|p| p.source == GMAIL);
            gmail(of_gmail.and_then(|p| p.gmail_user.as_deref()).unwrap_or_default())
        }
        (_, None) => Identity::new(FIXTURE, ""),
        (_, Some(p)) => p.world.as_deref().map_or_else(server, fixture),
    })
}

/// Whether the run takes a task that acts through the server to a fixture
/// world, where nothing is sent.
pub(crate) fn leaves_server(recorded: Option<&Identity>, run: &Identity) -> bool {
    run.connector() == FIXTURE && recorded.is_some_and(|r| r.connector() == SERVER)
}

/// Whether the run is anything else than what is recorded. One without a
/// source brings nothing new to record.
fn changes(recorded: Option<&Identity>, run: &Identity) -> bool {
    run.connector() != SERVER && recorded.is_none_or(|r| !r.admits(run))
}

/// The `source` column and parameter of a run that has one.
fn source_of(run: &Identity) -> &'static str {
    if run.connector() == GMAIL { GMAIL } else { FIXTURE }
}

/// Whether this run may work as `run` instead of what the task records.
/// Called before the claim, so a refusal changes nothing.
pub(crate) fn check_change(
    db: &Db,
    task: &Task,
    params: Option<&RunParams>,
    run: &Identity,
    now: &Timestamp,
) -> Result<()> {
    let recorded = recorded(task, params);
    if !changes(recorded.as_ref(), run) {
        return Ok(());
    }
    if let Some(driver) = params.and_then(|p| p.driver) {
        driver.check(&task.kind, source_of(run), run.connector() == FIXTURE)?;
    }
    recorded.map_or(Ok(()), |recorded| refuse_open_work(db, task, &recorded, run, now))
}

/// How a mail approved for a task leaves.
pub(crate) enum MailRoute {
    /// The sender this server is configured with.
    Configured,
    /// A file on this machine.
    Outbox,
    /// The connector the task ran through, from the address it ran as.
    Connector { sender: Arc<dyn MailSender>, from: String },
    /// Nobody can say from which address; how the user can.
    Unknown(String),
}

pub(crate) fn mail_route(db: &Db, task: &Task) -> Result<MailRoute> {
    let params = RunParams::load(db, &task.id)?;
    match recorded(task, params.as_ref()) {
        Some(identity) if identity.connector() == GMAIL => Ok(match identity.subject() {
            Some(from) => MailRoute::Connector {
                sender: Arc::new(GmailSender::new(GmailConfig::cli_path())),
                from: from.to_string(),
            },
            None => MailRoute::Unknown(format!(
                "请先运行 `hatch task run --task {} --source gmail --gmail-user <邮箱> --out <目录>` 指明账户；任务已结束时请重新提交",
                task.id
            )),
        }),
        // T02: a fixture run never leaves the machine, whatever sender
        // this server is configured with.
        _ if is_fixture_run(db, task)? => Ok(MailRoute::Outbox),
        _ => Ok(MailRoute::Configured),
    }
}

/// Record what this run works as, on the task row and in its run
/// parameters, so approvals and a later resume follow it. Returns the
/// parameters as they are now.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record(
    db: &Db,
    task: &Task,
    params: Option<RunParams>,
    run: &Identity,
    world: &World,
    world_dir: Option<&Path>,
    gmail: Option<&GmailRun>,
    out_dir: &Path,
    now: &Timestamp,
) -> Result<Option<RunParams>> {
    let recorded = recorded(task, params.as_ref());
    let changed = changes(recorded.as_ref(), run);
    let on_gmail = run.connector() == GMAIL;
    db.transaction(|_| {
        // Again, now that the task is claimed: the worker before this one
        // may have gone on after [`check_change`].
        if let Some(recorded) = recorded.filter(|_| changed) {
            refuse_open_work(db, task, &recorded, run, now)?;
        }
        if changed || task.source.is_empty() {
            TaskStore::new(db).set_source(&task.id, source_of(run), now)?;
        }
        let identity = run.to_string();
        if run.connector() != SERVER && task.run_identity != identity {
            TaskStore::new(db).set_run_identity(&task.id, &identity, now)?;
        }
        let Some(stored) = params else {
            return Ok(None);
        };
        let mut p = stored.clone();
        // What this run reads is what a retry must read, also when the
        // task was on Gmail already and got another scope. The persona
        // stands in only for a caller without one.
        match (on_gmail, gmail) {
            (true, Some(g)) => p.follow_gmail_run(g),
            (true, None) if changed => {
                p.gmail_user = Some(world.persona.email.clone());
                p.gmail_name = Some(world.persona.name.clone());
                p.timezone = world.persona.timezone.clone();
            }
            _ => {}
        }
        if changed {
            p.source = source_of(run).into();
            p.world = world_dir.filter(|_| !on_gmail).map(absolute);
            // The files of this run are where a resume must look.
            p.out_dir = Some(absolute(out_dir));
        }
        if p == stored {
            return Ok(Some(p));
        }
        p.update(db, &task.id, now)?;
        Ok(Some(p))
    })
}

fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}
