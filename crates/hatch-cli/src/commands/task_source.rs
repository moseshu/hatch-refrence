//! The connectors a task can run through, and what each acts on.
//!
//! The rule that work stays with the identity it was begun as is in
//! [`super::task_identity`]. Here are the identities themselves, how the
//! task records them ([`record`]). An approval is executed later, possibly
//! by another process, from what the task records. A fixture's data stays
//! apart from the user's ([`data_of`]).

use super::task_identity::{refuse_open_work, Identity};
use super::task_run_params::RunParams;
use hatch_connectors::mail::fixture::FileOutbox;
use hatch_connectors::MailRepo;
use hatch_core::time::Timestamp;
use hatch_core::Result;
use hatch_eval::runner::seed_world;
use hatch_eval::World;
use hatch_office::{simulated_registry, CreateEventExecutor, SendEmailExecutor, SimulatedExecutor};
use hatch_store::Db;
use hatch_tasks::{ExecStatus, Task, TaskStore, UnitStore};
use hatch_tools::builtin::default_registry;
use hatch_tools::{ExecutorRegistry, Registry};
use hatch_triage::repo::TriageRepo;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A Gmail account, by its address: recorded by an earlier version, which
/// ran tasks over one. No run is one any more.
const GMAIL: &str = "gmail";
/// A fixture world, by its directory: nothing leaves this machine.
const FIXTURE: &str = "fixture";
/// No source of its own: a chat task that acts through the server's
/// configured executors.
const SERVER: &str = "server";

/// Why a task cannot be run over `source`.
pub(crate) fn no_such_source(source: &str) -> String {
    match source {
        GMAIL => "source gmail 已停用：外部账户改由 MCP 连接器提供，请启用对应的连接器后在对话里提出".into(),
        other => format!("未知来源 {other}（只有 fixture）"),
    }
}

/// One mailbox whatever the case it is written in.
fn gmail(address: &str) -> Identity {
    Identity::new(GMAIL, &address.to_ascii_lowercase())
}

pub(crate) fn fixture(dir: &Path) -> Identity {
    let dir = dir.canonicalize().unwrap_or_else(|_| absolute(dir));
    Identity::new(FIXTURE, &dir.to_string_lossy())
}

pub(crate) fn server() -> Identity {
    Identity::new(SERVER, "")
}

/// What a run works as.
pub(crate) fn of_run(world_dir: Option<&Path>) -> Identity {
    world_dir.map_or_else(server, fixture)
}

/// Whether the run is the user's own. A fixture world has a directory; a task
/// from the chat has none.
fn is_real(world: &World) -> bool {
    world.dir.as_os_str().is_empty()
}

/// The database what the task works on is in: the
/// user's own, or for a fixture world one of the task's alone. The task
/// itself, its approvals and its usage are on record in `db` either way.
pub(crate) fn data_of(db: &Arc<Db>, world: &World, task_id: &str) -> Result<Arc<Db>> {
    if is_real(world) { Ok(Arc::clone(db)) } else { db.sandbox(task_id) }
}

/// Put the world where [`data_of`] says. The real user's is there already.
pub(crate) fn prepare_data(db: &Arc<Db>, world: &World, task_id: &str, now: &Timestamp) -> Result<()> {
    if is_real(world) {
        return Ok(());
    }
    let data = data_of(db, world, task_id)?;
    seed_world(&data, world, now)?;
    // Sorted by an earlier version, which kept fixture mail among the
    // user's: the steps still to come look for it here.
    let sorted = UnitStore::new(db).get_step(task_id, "triage")?.is_some_and(|s| s.status == ExecStatus::Done);
    let (account, mails) = (&world.persona.email, MailRepo::new(&data));
    if sorted && mails.recent(account, 1)?.is_empty() {
        for m in &world.mailbox {
            let (id, _) = mails.store(account, &m.to_parsed()?, now)?;
            if let Some(result) = TriageRepo::new(db).get(&id)? {
                TriageRepo::new(&data).save(&result, now)?;
            }
        }
    }
    Ok(())
}

/// The tools a turn over this world has: the server's own, or the made-up
/// accounts in `data`.
pub(crate) fn tools_for(data: &Arc<Db>, world: &World) -> Registry {
    if is_real(world) { default_registry() } else { simulated_registry(data) }
}

/// What a plan or invite over a fixture world sends mail and books events
/// with: a file in `out_dir`, and `data`. Any other run has neither.
pub(crate) fn office_executors(data: &Arc<Db>, world: &World, out_dir: &Path) -> Result<ExecutorRegistry> {
    if is_real(world) {
        return Ok(ExecutorRegistry::new());
    }
    let from = &world.persona.email;
    let mail = SendEmailExecutor::new(Arc::new(FileOutbox::new(out_dir, from)?), from);
    let calendar = SimulatedExecutor::new(Arc::new(CreateEventExecutor), Arc::clone(data));
    Ok(ExecutorRegistry::new().with(Arc::new(mail)).with(Arc::new(calendar)))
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
        driver.check(&task.kind, FIXTURE, run.connector() == FIXTURE)?;
    }
    recorded.map_or(Ok(()), |recorded| refuse_open_work(db, task, &recorded, run, now))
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
    world_dir: Option<&Path>,
    out_dir: &Path,
    now: &Timestamp,
) -> Result<Option<RunParams>> {
    let recorded = recorded(task, params.as_ref());
    let changed = changes(recorded.as_ref(), run);
    db.transaction(|_| {
        // Again, now that the task is claimed: the worker before this one
        // may have gone on after [`check_change`].
        if let Some(recorded) = recorded.filter(|_| changed) {
            refuse_open_work(db, task, &recorded, run, now)?;
        }
        if changed || task.source.is_empty() {
            TaskStore::new(db).set_source(&task.id, FIXTURE, now)?;
        }
        let identity = run.to_string();
        if run.connector() != SERVER && task.run_identity != identity {
            TaskStore::new(db).set_run_identity(&task.id, &identity, now)?;
        }
        let Some(stored) = params else {
            return Ok(None);
        };
        let mut p = stored.clone();
        if changed {
            p.source = FIXTURE.into();
            p.world = world_dir.map(absolute);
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
