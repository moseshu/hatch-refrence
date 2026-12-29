//! T09a: every piece of derived work is traced back to the conversation that
//! asked for it, by what the runtime recorded, and to none when the records
//! are missing or disagree.

use hatch_core::time::{now, parse_rfc3339};
use hatch_store::{lineage, params, Db};

const AT: &str = "2026-12-01T00:00:00Z";

fn root(db: &Db, origin: &str) -> Option<String> {
    lineage::root(&db.conn(), origin).unwrap()
}

fn record(db: &Db, origin: &str, source: &str) {
    lineage::record(&db.conn(), origin, source, &parse_rfc3339(AT).unwrap()).unwrap();
}

fn chat(id: &str) -> Option<String> {
    Some(format!("chat:{id}"))
}

fn task(db: &Db, id: &str, parent: &str, plan: &str) {
    db.conn()
        .execute(
            "INSERT INTO tasks(id, kind, title, owner, parent_task, status, last_heartbeat, created_at, updated_at, plan_id) \
             VALUES(?1, 'react', 't', 'o', ?2, 'running', ?4, ?4, ?4, ?3)",
            params![id, parent, plan, AT],
        )
        .unwrap();
}

fn plan(db: &Db, id: &str) {
    db.conn()
        .execute(
            "INSERT INTO plans(id, task, status, created_at, updated_at) VALUES(?1, 't', 'approved', ?2, ?2)",
            params![id, AT],
        )
        .unwrap();
}

fn job(db: &Db, id: &str, name: &str) {
    db.conn()
        .execute(
            "INSERT INTO jobs(id, name, kind, schedule, owner, delivery, catch_up, max_failures, timeout_secs, enabled, created_at, anchor_at) \
             VALUES(?1, ?2, 'agent_prompt', 'every 1h', 'me', 'digest', 'skip', 3, 60, 1, ?3, ?3)",
            params![id, name, AT],
        )
        .unwrap();
}

fn run(db: &Db, id: &str, job: &str, operation: &str) {
    db.conn()
        .execute(
            "INSERT INTO job_runs(id, job_id, trigger, started_at, status, operation) \
             VALUES(?1, ?2, 'schedule', ?3, 'ok', ?4)",
            params![id, job, AT, operation],
        )
        .unwrap();
}

fn sub_agent(db: &Db, id: &str, parent: &str) {
    db.conn()
        .execute(
            "INSERT INTO subagent_runs(id, parent, session, depth, agent_type, task, status, started_at) \
             VALUES(?1, ?2, 's1', 1, 'execute', 't', 'running', ?3)",
            params![id, parent, AT],
        )
        .unwrap();
}

#[test]
fn the_entries_of_a_conversation_are_one() {
    let db = Db::open_in_memory().unwrap();
    for origin in ["chat:s1", "api:s1", "wake:s1"] {
        assert_eq!(root(&db, origin), chat("s1"), "{origin}");
    }
    assert_ne!(root(&db, "chat:s2"), chat("s1"));
    assert_eq!(root(&db, ""), None);
}

/// Each kind of work by the record it has of its own.
#[test]
fn work_is_traced_by_its_own_records() {
    let db = Db::open_in_memory().unwrap();
    task(&db, "t1", "", "p1");
    task(&db, "t2", "t1", "");
    sub_agent(&db, "sa_1", "session:s1");
    sub_agent(&db, "sa_2", "sa_x");
    plan(&db, "p1");
    plan(&db, "p2");
    job(&db, "j1", "daily");
    run(&db, "r1", "j1", "");
    run(&db, "r2", "j1", "r1");
    run(&db, "r3", "j1", "op3");
    record(&db, "task:t1", "wake:s1");
    record(&db, "job:j1", "api:s1");
    for origin in [
        "task:t1", "task:t1:step-2", "task:t2", "plan:p1", "plan:p1:v3", "scheduled:daily#run:r1",
        "scheduled:daily#run:op3", "subagent:sa_1",
    ] {
        assert_eq!(root(&db, origin), chat("s1"), "{origin}");
    }
    // Asked for by nobody else, they are a source themselves.
    assert_eq!(root(&db, "plan:p2:v1").as_deref(), Some("plan:p2"));
    // No record at all: it cannot be told.
    for origin in ["task:gone", "plan:gone:v1", "scheduled:gone#run:r9", "subagent:gone"] {
        assert_eq!(root(&db, origin), None, "{origin}");
    }
}

/// A plan the task has since replaced is still its plan.
#[test]
fn a_recorded_source_outlives_the_record_of_the_work() {
    let db = Db::open_in_memory().unwrap();
    task(&db, "t1", "", "p2");
    record(&db, "task:t1", "chat:s1");
    record(&db, "plan:p1", "task:t1");
    assert_eq!(root(&db, "plan:p1:v1"), chat("s1"));
    assert_eq!(root(&db, "plan:p2:v1"), chat("s1"));
}

/// A name does not tell which job ran: the job may have been deleted, and
/// another conversation may have made one of that name since.
#[test]
fn a_run_is_traced_by_its_job_not_by_a_name() {
    let db = Db::open_in_memory().unwrap();
    job(&db, "job_1", "daily");
    run(&db, "r1", "job_1", "r1");
    record(&db, "job:job_1", "chat:s1");
    db.conn().execute("DELETE FROM jobs WHERE id = 'job_1'", []).unwrap();
    job(&db, "job_2", "daily");
    run(&db, "r2", "job_2", "r2");
    record(&db, "job:job_2", "chat:s2");
    assert_eq!(root(&db, "scheduled:daily#run:r1"), chat("s1"));
    assert_eq!(root(&db, "scheduled:daily#run:r2"), chat("s2"));
    for origin in ["scheduled:daily#run:unrecorded", "scheduled:daily", "scheduled:other#run:r2"] {
        assert_eq!(root(&db, origin), None, "{origin}");
    }
}

/// Several tasks may run one plan. It acts for a conversation only when all
/// of them do, whether the source was recorded before the second one came
/// along or never.
#[test]
fn a_plan_of_several_tasks_acts_for_what_they_agree_on() {
    for recorded in [false, true] {
        for (other, expected) in [(Some("api:s1"), chat("s1")), (Some("chat:s2"), None), (None, None)] {
            let case = format!("recorded={recorded} {other:?}");
            let db = Db::open_in_memory().unwrap();
            plan(&db, "p1");
            task(&db, "t1", "", "p1");
            record(&db, "task:t1", "chat:s1");
            if recorded {
                record(&db, "plan:p1", "task:t1");
            }
            assert_eq!(root(&db, "plan:p1:v1"), chat("s1"), "{case}");
            task(&db, "t2", "", "p1");
            if let Some(other) = other {
                record(&db, "task:t2", other);
            }
            assert_eq!(root(&db, "plan:p1:v1"), expected, "{case}");
            // Recording the second one too changes nothing.
            record(&db, "plan:p1", "task:t2");
            assert_eq!(root(&db, "plan:p1:v1"), expected, "{case}");
        }
    }
}

#[test]
fn records_that_disagree_tell_nothing() {
    let db = Db::open_in_memory().unwrap();
    record(&db, "task:t1", "chat:s1");
    record(&db, "task:t1", "api:s1");
    assert_eq!(root(&db, "task:t1"), chat("s1"), "the same conversation twice");
    record(&db, "task:t1", "chat:s2");
    record(&db, "subagent:sa_1", "task:t1");
    for origin in ["task:t1", "subagent:sa_1"] {
        assert_eq!(root(&db, origin), None, "{origin}");
    }
    // Saying it again does not settle it.
    record(&db, "task:t1", "chat:s1");
    assert_eq!(root(&db, "task:t1"), None);
}

/// First known only as itself, it may still be told whom it acts for.
#[test]
fn an_origin_recorded_as_its_own_source_can_get_one() {
    let db = Db::open_in_memory().unwrap();
    record(&db, "subagent:sa_1", "subagent:sa_1");
    assert_eq!(root(&db, "subagent:sa_1").as_deref(), Some("subagent:sa_1"));
    record(&db, "subagent:sa_1", "chat:s1");
    assert_eq!(root(&db, "subagent:sa_1"), chat("s1"));
}

#[test]
fn a_circle_has_no_source() {
    let db = Db::open_in_memory().unwrap();
    record(&db, "task:t1", "task:t2");
    record(&db, "task:t2", "task:t1");
    assert_eq!(root(&db, "task:t1"), None);
}

/// A database from before sources were recorded: what it still tells about
/// jobs, their runs and conversations, and the sessions of tasks.
#[test]
fn an_upgrade_records_what_the_old_records_tell() {
    let db = Db::open_in_memory().unwrap();
    job(&db, "job_1", "daily");
    task(&db, "t1", "", "");
    let c = db.conn();
    c.execute(
        "INSERT INTO approvals(id, idempotency_key, kind, action_class, title, preview, payload, payload_hash, reasons, status, origin, created_at, expires_at) \
         VALUES('apr_1', 'k', 'create_job', 'write_schedule', '', '', '{}', '', '[]', 'executed', 'api:s1', ?1, ?1)",
        params![AT],
    )
    .unwrap();
    c.execute(
        "INSERT INTO action_ledger(idempotency_key, kind, status, result, started_at) VALUES('k', 'create_job', 'done', 'created job_1', ?1)",
        params![AT],
    )
    .unwrap();
    c.execute(
        "INSERT INTO job_runs(id, job_id, trigger, started_at, status, operation) VALUES('r', 'job_1', 'schedule', ?1, 'ok', 'op1')",
        params![AT],
    )
    .unwrap();
    c.execute("INSERT INTO job_conversations(job_id, conversation) VALUES('job_1', 's_job')", []).unwrap();
    c.execute("INSERT INTO sessions(id, created_at, title) VALUES('s_task', ?1, 'task:t1')", params![AT]).unwrap();
    for table in ["origin_sources", "write_sources"] {
        c.execute(&format!("DROP TABLE {table}"), []).unwrap();
    }
    drop(c);
    db.set_meta("schema_version", "36").unwrap();
    db.migrate().unwrap();

    for origin in ["job:job_1", "scheduled:daily#run:op1", "chat:s_job", "wake:s_job"] {
        assert_eq!(root(&db, origin), chat("s1"), "{origin}");
    }
    assert_eq!(root(&db, "chat:s_task").as_deref(), Some("task:t1"));

    // A write attempted before that keeps the conversation it is traced to.
    assert_eq!(lineage::write_source(&db.conn(), "apr_1").unwrap(), chat("s1"));

    // Once only: what was recorded since is kept.
    record(&db, "task:t1", "chat:s1");
    db.migrate().unwrap();
    assert_eq!(root(&db, "api:s_task"), chat("s1"));
    lineage::record(&db.conn(), "job:job_1", "chat:s1", &now()).unwrap();
    assert_eq!(root(&db, "job:job_1"), chat("s1"), "the upgrade recorded the same");
}
