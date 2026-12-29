use super::*;

#[test]
fn migrate_is_idempotent() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    assert_eq!(
        db.meta("schema_version").unwrap().as_deref(),
        Some(SCHEMA_VERSION.to_string()).as_deref()
    );
    assert_eq!(db.meta("build").unwrap().as_deref(), Some(hatch_core::BUILD_TAG));
    assert_eq!(db.meta("job_firings_recovered_v1").unwrap().as_deref(), Some("1"));
    assert_eq!(db.meta("approval_corrections_recorded_v2").unwrap().as_deref(), Some("1"));
    assert_eq!(db.meta("origin_sources_recorded_v1").unwrap().as_deref(), Some("1"));
    assert_eq!(db.meta("write_sources_recorded_v1").unwrap().as_deref(), Some("1"));
    for t in Db::tables() {
        assert_eq!(
            db.count(t).unwrap(),
            if *t == "meta" { 6 } else { 0 },
            "{t}"
        );
    }
}

/// v9: a pre-v9 `claims` table (no `salience`/`last_used_at`) gains
/// both columns on migrate, old rows get the documented defaults.
#[test]
fn v9_columns_migrate_old_claims() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO claims(id, subject, text, tags, source, trust, confidence, created_at, inferred) VALUES('clm_old', 'user', 'old', '[]', 'user:chat', 'user', 0.9, '2026-01-01T00:00:00Z', 0)",
            [],
        )
        .unwrap();
    db.conn()
        .execute("ALTER TABLE claims DROP COLUMN salience", [])
        .unwrap();
    db.conn()
        .execute("ALTER TABLE claims DROP COLUMN last_used_at", [])
        .unwrap();
    db.migrate().unwrap();
    let (salience, last_used): (f64, Option<String>) = db
        .conn()
        .query_row(
            "SELECT salience, last_used_at FROM claims WHERE id = 'clm_old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(salience, 0.5);
    assert!(last_used.is_none());
    db.migrate().unwrap();
}

/// v26: a pre-v26 `approvals` table (no `turn_id`) gains the
/// column on migrate; old rows get '' (unbound) and never match
/// a real turn.
#[test]
fn v26_turn_id_migrates_old_approvals() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO approvals(id, idempotency_key, kind, action_class, title, preview, payload, payload_hash, reasons, status, origin, created_at, expires_at, decided_at, note, turn_id)
                 VALUES('apr_old', 'k_old', 'ask_user', 'read_personal', 't', 'p', '{}', 'h', '[]', 'pending', 'chat:s1', '2026-11-24T00:00:00Z', '2026-11-24T00:05:00Z', NULL, '', 'turn-9')",
            [],
        )
        .unwrap();
    // A database that old has no trigger reading the column either.
    db.conn()
        .execute_batch("DROP TRIGGER approvals_of_task_turns; ALTER TABLE approvals DROP COLUMN turn_id")
        .unwrap();
    db.migrate().unwrap();
    let turn_id: String = db
        .conn()
        .query_row(
            "SELECT turn_id FROM approvals WHERE id = 'apr_old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(turn_id, "");
    db.migrate().unwrap();
}

/// v26: a pre-v26 `task_units` table (no `intent_text`) gains
/// the column on migrate; old units get '' (no recorded intent)
/// and resume falls back to the raw prompt for those.
#[test]
fn v26_intent_text_migrates_old_units() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO task_units(task_id, unit_seq, step_id, calls_json, status, model_calls, tool_calls, created_at, updated_at, turn_id, intent_digest, intent_text, batch_taint)
                 VALUES('tsk_old', 1, 'gather', '[]', 'pending', 0, 0, '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', 'turn-9', 'd', 'old intent', 0)",
            [],
        )
        .unwrap();
    db.conn()
        .execute("ALTER TABLE task_units DROP COLUMN intent_text", [])
        .unwrap();
    db.migrate().unwrap();
    let text: String = db
        .conn()
        .query_row(
            "SELECT intent_text FROM task_units WHERE task_id = 'tsk_old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(text, "");
    db.migrate().unwrap();
}

/// v27: a pre-v27 `task_units` table (no `batch_step`) gains
/// the column on migrate; old units get -1 (no recorded step)
/// and never match a real decision batch.
#[test]
fn v27_batch_step_migrates_old_units() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO task_units(task_id, unit_seq, step_id, calls_json, status, model_calls, tool_calls, created_at, updated_at, turn_id, intent_digest, intent_text, batch_taint, batch_step)
                 VALUES('tsk_old', 1, 'gather', '[]', 'pending', 0, 0, '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', 'turn-9', 'd', 'old intent', 0, 3)",
            [],
        )
        .unwrap();
    db.conn()
        .execute("ALTER TABLE task_units DROP COLUMN batch_step", [])
        .unwrap();
    db.migrate().unwrap();
    let step: i64 = db
        .conn()
        .query_row(
            "SELECT batch_step FROM task_units WHERE task_id = 'tsk_old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(step, -1);
    db.migrate().unwrap();
}

/// v28: a pre-v28 `task_units` table (no `origin`) gains the
/// column on migrate; old units get '' (unknown origin) and
/// the task runner can recover the origin from its chat session.
#[test]
fn v28_origin_migrates_old_units() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO task_units(task_id, unit_seq, step_id, calls_json, status, model_calls, tool_calls, created_at, updated_at, turn_id, intent_digest, intent_text, batch_taint, batch_step)
                 VALUES('tsk_old', 1, 'gather', '[]', 'pending', 0, 0, '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', 'turn-9', 'd', 'old intent', 0, 3)",
            [],
        )
        .unwrap();
    db.conn()
        .execute("ALTER TABLE task_units DROP COLUMN origin", [])
        .unwrap();
    db.migrate().unwrap();
    let origin: String = db
        .conn()
        .query_row(
            "SELECT origin FROM task_units WHERE task_id = 'tsk_old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(origin, "");
    assert_eq!(db.meta("schema_version").unwrap().as_deref(), Some(SCHEMA_VERSION.to_string().as_str()));
    db.migrate().unwrap();
}

#[test]
fn v29_preserves_old_verdicts_without_attempt_timings() {
    let db = Db::open_in_memory().unwrap();
    db.conn().execute("ALTER TABLE intent_verdicts DROP COLUMN attempts_json", []).unwrap();
    db.conn().execute("INSERT INTO intent_verdicts(turn_id, verdict) VALUES ('old-turn', 'allow')", []).unwrap();
    db.migrate().unwrap();
    db.migrate().unwrap();
    let (verdict, attempts): (String, String) = db.conn().query_row(
        "SELECT verdict, attempts_json FROM intent_verdicts WHERE turn_id = 'old-turn'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((verdict.as_str(), attempts.as_str()), ("allow", "[]"));
}

/// v18: a pre-v18 `notifications` table (no `task_id` / `kind`)
/// migrates on open. The index on `(task_id, delivered)` used to
/// live in the schema batch, which runs before the ALTERs that add
/// those columns — so opening any pre-v18 database failed with
/// "no such column: task_id". The index is now created after the
/// ALTERs; this test pins that order.
#[test]
fn v18_columns_migrate_old_notifications() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO notifications(id, ts, delivery, priority, text, ref_id, delivered, task_id, kind)
                 VALUES('ntf_old', '2026-11-01T00:00:00Z', 'inbox', 'normal', 'old note', 'r:1', 0, 'tsk_old', 'completed')",
            [],
        )
        .unwrap();
    db.conn()
        .execute("DROP INDEX IF EXISTS notifications_task", [])
        .unwrap();
    db.conn()
        .execute("ALTER TABLE notifications DROP COLUMN task_id", [])
        .unwrap();
    db.conn()
        .execute("ALTER TABLE notifications DROP COLUMN kind", [])
        .unwrap();
    // Would fail with "no such column: task_id" before the fix.
    db.migrate().unwrap();
    let (task_id, kind): (String, String) = db
        .conn()
        .query_row(
            "SELECT task_id, kind FROM notifications WHERE id = 'ntf_old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(task_id, "");
    assert_eq!(kind, "");
    let index: Option<String> = db
        .conn()
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'notifications_task'",
            [],
            |r| r.get(0),
        )
        .ok();
    assert_eq!(index.as_deref(), Some("notifications_task"));
    db.migrate().unwrap();
}

/// v10: a pre-v10 `plans` table (no `goal` / `current_step` /
/// `milestones_json`) gains all three columns on migrate, old rows
/// get the documented defaults.
#[test]
fn v10_columns_migrate_old_plans() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO plans(id, task, status, model, created_at, updated_at) VALUES('pln_old', '做 X', 'approved', '', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    db.conn()
        .execute("ALTER TABLE plans DROP COLUMN goal", [])
        .unwrap();
    db.conn()
        .execute("ALTER TABLE plans DROP COLUMN current_step", [])
        .unwrap();
    db.conn()
        .execute("ALTER TABLE plans DROP COLUMN milestones_json", [])
        .unwrap();
    db.migrate().unwrap();
    let (goal, current_step, milestones): (String, String, String) = db
        .conn()
        .query_row(
            "SELECT goal, current_step, milestones_json FROM plans WHERE id = 'pln_old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(goal, "");
    assert_eq!(current_step, "");
    assert_eq!(milestones, "[]");
    db.migrate().unwrap();
}

#[test]
fn audit_redacts_secrets() {
    let db = Db::open_in_memory().unwrap();
    db.audit("test", "login", "验证码是 123456").unwrap();
    let tail = db.audit_tail(5).unwrap();
    assert_eq!(tail.len(), 1);
    assert!(!tail[0].detail.contains("123456"));
}

#[test]
fn transaction_rolls_back() {
    let db = Db::open_in_memory().unwrap();
    let r: Result<()> = db.transaction(|c| {
        c.execute("INSERT INTO meta(key, value) VALUES('a', 'b')", [])
            .db()?;
        Err(Error::Invalid("boom".into()))
    });
    assert!(r.is_err());
    assert_eq!(db.meta("a").unwrap(), None);
    assert!(db.count("drop table x").is_err());
}

/// A transaction opened inside another one is a savepoint of it: its
/// failure undoes only its own writes, and nothing it wrote survives
/// the enclosing transaction failing.
#[test]
fn transactions_nest_as_savepoints_of_the_outermost() {
    let db = Db::open_in_memory().unwrap();
    db.transaction(|c| {
        c.execute("INSERT INTO meta(key, value) VALUES('outer', '1')", [])
            .db()?;
        let inner: Result<()> = db.transaction(|c| {
            c.execute("INSERT INTO meta(key, value) VALUES('lost', '1')", [])
                .db()?;
            Err(Error::Invalid("inner".into()))
        });
        assert!(inner.is_err());
        db.transaction(|c| {
            c.execute("INSERT INTO meta(key, value) VALUES('kept', '1')", [])
                .db()?;
            Ok(())
        })
    })
    .unwrap();
    assert_eq!(db.meta("outer").unwrap().as_deref(), Some("1"));
    assert_eq!(db.meta("kept").unwrap().as_deref(), Some("1"));
    assert_eq!(db.meta("lost").unwrap(), None);

    let all: Result<()> = db.transaction(|_| {
        db.transaction(|c| {
            c.execute("INSERT INTO meta(key, value) VALUES('inner_ok', '1')", [])
                .db()?;
            Ok(())
        })?;
        Err(Error::Invalid("outer".into()))
    });
    assert!(all.is_err());
    assert_eq!(db.meta("inner_ok").unwrap(), None);
    // The connection is usable for a fresh top-level transaction.
    db.transaction(|c| {
        c.execute("INSERT INTO meta(key, value) VALUES('after', '1')", [])
            .db()?;
        Ok(())
    })
    .unwrap();
    assert_eq!(db.meta("after").unwrap().as_deref(), Some("1"));
}#[test]
fn file_database_persists() {
    let dir = std::env::temp_dir().join(format!("hatch-store-{}", std::process::id()));
    let path = dir.join("t.db");
    {
        let db = Db::open(&path).unwrap();
        db.set_meta("k", "v").unwrap();
    }
    let db = Db::open(&path).unwrap();
    assert_eq!(db.meta("k").unwrap().as_deref(), Some("v"));
    let _ = std::fs::remove_dir_all(dir);
}

/// v21: a pre-v21 `subagent_runs` table (no `subtask_id`) gains
/// the column on migrate; old runs are unbound ('').
#[test]
fn v21_subtask_id_migrates_old_runs() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO subagent_runs(id, parent, session, depth, agent_type, task, status, started_at)
                 VALUES('sa_old', 'session:s', 's', 1, 'explore', '做 X', 'completed', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    db.conn()
        .execute("ALTER TABLE subagent_runs DROP COLUMN subtask_id", [])
        .unwrap();
    db.migrate().unwrap();
    let bound: String = db
        .conn()
        .query_row(
            "SELECT subtask_id FROM subagent_runs WHERE id = 'sa_old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bound, "");
    db.migrate().unwrap();
}

#[test]
fn shared_across_threads_and_reentrant_inside_transactions() {
    fn assert_sync<T: Sync + Send>() {}
    assert_sync::<Db>();
    let db = Db::open_in_memory().unwrap();
    std::thread::scope(|s| {
        for t in 0..4 {
            let db = &db;
            s.spawn(move || {
                for i in 0..25 {
                    db.audit("t", "e", &format!("{t}-{i}")).unwrap();
                }
            });
        }
    });
    assert_eq!(db.count("audit").unwrap(), 100);
    // A nested call on the same thread inside a transaction must not deadlock.
    db.transaction(|c| {
        c.execute("INSERT INTO meta(key, value) VALUES('x', '1')", [])
            .db()?;
        db.audit("t", "inside", "tx")
    })
    .unwrap();
    assert_eq!(db.meta("x").unwrap().as_deref(), Some("1"));
}

/// An approval asked for by a task's recorded turn, by class.
fn asked_by_turn(db: &Db, id: &str, class: &str, status: &str, turn: &str) {
    db.conn()
        .execute(
            "INSERT INTO approvals(id, idempotency_key, kind, action_class, title, preview, payload, payload_hash, reasons, status, origin, created_at, expires_at, decided_at, note, turn_id)
                 VALUES(?1, ?1, 'k', ?2, 't', 'p', '{}', 'h', '[]', ?3, 'chat:s1', '2026-11-24T00:00:00Z', '2026-11-27T00:00:00Z', NULL, '', ?4)",
            [id, class, status, turn],
        )
        .unwrap();
}

fn bound(db: &Db) -> Vec<(String, String, i64, String)> {
    let conn = db.conn();
    let mut rows = conn
        .prepare("SELECT approval_id, task_id, plan_version, step_id FROM task_approvals ORDER BY approval_id")
        .unwrap();
    let rows = rows
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap();
    rows.map(|row| row.unwrap()).collect()
}

#[test]
fn what_a_task_turn_asks_for_is_bound_to_the_task_at_once() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute_batch(
            "INSERT INTO tasks(id, kind, title, owner, status, last_heartbeat, created_at, updated_at, plan_version)
                 VALUES('tsk_1', 'react', 't', 'chat', 'running', '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', 3);
             INSERT INTO task_units(task_id, unit_seq, step_id, calls_json, status, model_calls, tool_calls, created_at, updated_at, turn_id)
                 VALUES('tsk_1', 1, 'gather', '[]', 'pending', 0, 0, '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', 'turn-1'),
                       ('tsk_1', 2, 'gather', '[]', 'pending', 0, 0, '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', 'turn-1');",
        )
        .unwrap();
    asked_by_turn(&db, "apr_1", "send_message", "pending", "turn-1");
    // A question, a page, a chat turn's mail, and one of no turn at all.
    asked_by_turn(&db, "apr_2", "read_personal", "pending", "turn-1");
    asked_by_turn(&db, "apr_3", "fetch_web", "pending", "turn-1");
    asked_by_turn(&db, "apr_4", "send_message", "pending", "turn-chat");
    asked_by_turn(&db, "apr_5", "send_message", "pending", "");
    let row = |id: &str, version| (id.to_string(), "tsk_1".to_string(), version, "gather".to_string());
    assert_eq!(bound(&db), [row("apr_1", 3)]);

    // A database from before the rule: what is still undecided is bound
    // to the first version, once.
    db.conn()
        .execute_batch("DROP TRIGGER approvals_of_task_turns; DELETE FROM task_approvals;")
        .unwrap();
    asked_by_turn(&db, "apr_6", "send_message", "executed", "turn-1");
    db.migrate().unwrap();
    assert_eq!(bound(&db), [row("apr_1", 1)]);
    db.conn().execute("DELETE FROM task_approvals", []).unwrap();
    db.migrate().unwrap();
    assert!(bound(&db).is_empty());
}

#[test]
fn a_task_from_before_identities_were_recorded_has_none() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute_batch(
            "ALTER TABLE tasks DROP COLUMN run_identity;
             INSERT INTO tasks(id, kind, title, owner, status, last_heartbeat, created_at, updated_at, source)
                 VALUES('tsk_1', 'react', 't', 'chat', 'queued', '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', '2026-11-24T00:00:00Z', 'gmail');",
        )
        .unwrap();
    db.migrate().unwrap();
    db.migrate().unwrap();
    let identity: String = db
        .conn()
        .query_row("SELECT run_identity FROM tasks WHERE id = 'tsk_1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(identity, "");
}

#[test]
fn calls_from_before_the_split_move_only_where_the_records_prove_the_script() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute_batch("ALTER TABLE task_units DROP COLUMN simulated_calls; ALTER TABLE task_units DROP COLUMN undetermined_calls;")
        .unwrap();
    let script = r#"[{"id":"c-cal","name":"calendar_list","arguments":{}},{"id":"c-mail","name":"mail_search","arguments":{}}]"#;
    let world = r#"{"kind":"meeting-brief","world":"/w"}"#;
    // Task, its parameters, and its units: step, recorded calls.
    let none: Option<&str> = None;
    let units = [
        ("offline", Some(r#"{"driver":"scripted"}"#), "triage", "[]"),
        // Scripted on record, but run on a model since.
        ("switched", Some(r#"{"driver":"scripted"}"#), "usage", "[]"),
        ("switched", Some(r#"{"driver":"scripted"}"#), "gather", script),
        ("live", Some(r#"{"driver":"live","prompt":"\"driver\":\"scripted\""}"#), "triage", "[]"),
        // Fixtures from before the driver was recorded: the script's own
        // batch is known by its call ids, the rest could have been --live.
        ("fixture", Some(world), "triage", "[]"),
        ("fixture", Some(world), "gather", script),
        ("cli", none, "gather", r#"[{"id":"call_1","name":"mail_search","arguments":{}}]"#),
    ];
    for (seq, (id, params, step, calls)) in units.iter().enumerate() {
        if let Some(params) = params {
            db.conn()
                .execute(
                    "INSERT OR IGNORE INTO task_run_params(task_id, params_json, created_at, updated_at) VALUES(?1, ?2, 't', 't')",
                    [id, params],
                )
                .unwrap();
        }
        db.conn()
            .execute(
                "INSERT INTO task_units(task_id, unit_seq, step_id, calls_json, model_calls, created_at, updated_at) VALUES(?1, ?2, ?3, ?4, 9, 't', 't')",
                params![id, seq as i64, step, calls],
            )
            .unwrap();
    }
    db.migrate().unwrap();
    db.migrate().unwrap();
    let calls = |id: &str, step: &str| -> (i64, i64, i64) {
        db.conn()
            .query_row(
                "SELECT model_calls, simulated_calls, undetermined_calls FROM task_units WHERE task_id = ?1 AND step_id = ?2",
                [id, step],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    assert_eq!(calls("offline", "triage"), (0, 9, 0));
    assert_eq!(calls("switched", "usage"), (9, 0, 0), "预留的都是真实调用");
    assert_eq!(calls("switched", "gather"), (9, 0, 9));
    assert_eq!(calls("live", "triage"), (9, 0, 0));
    assert_eq!(calls("fixture", "gather"), (0, 9, 0));
    assert_eq!(calls("fixture", "triage"), (9, 0, 9));
    assert_eq!(calls("cli", "gather"), (9, 0, 9));
}

/// A sandbox is another database: the same one for the same name, after a
/// restart too, and nothing in it is found in the one it came from.
#[test]
fn a_sandbox_shares_nothing_with_its_database() {
    let dir = std::env::temp_dir().join(format!("hatch-sandbox-{}", std::process::id()));
    let path = dir.join("hatch.db");
    for db in [Db::open(&path).unwrap(), Db::open_in_memory().unwrap()] {
        db.sandbox("a").unwrap().set_meta("k", "made up").unwrap();
        assert_eq!(db.meta("k").unwrap(), None);
        assert_eq!(db.sandbox("a").unwrap().meta("k").unwrap().as_deref(), Some("made up"));
        assert_eq!(db.sandbox("b").unwrap().meta("k").unwrap(), None);
        for name in ["", "../x", "a/b", "a.b"] {
            assert!(db.sandbox(name).is_err(), "{name:?}");
        }
    }
    let again = Db::open(&path).unwrap().sandbox("a").unwrap();
    assert_eq!(again.meta("k").unwrap().as_deref(), Some("made up"));
    let _ = std::fs::remove_dir_all(dir);
}

/// v35: a triage run is attributed to the mailbox its receipt names.
#[test]
fn triage_runs_from_before_accounts_take_theirs_from_the_receipt() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute_batch(
            r#"ALTER TABLE workflow_runs DROP COLUMN account;
            INSERT INTO workflow_runs(run_id, workflow, started_at, status, receipt) VALUES
                ('named', 'mail_triage', 't', 'ok', '{"source":"alex@corp.example"}'),
                ('cut', 'mail_triage', 't', 'running', ''),
                ('odd', 'mail_triage', 't', 'ok', 'not json');"#,
        )
        .unwrap();
    db.migrate().unwrap();
    db.migrate().unwrap();
    let account = |id: &str| -> String {
        db.conn()
            .query_row("SELECT account FROM workflow_runs WHERE run_id = ?1", [id], |r| r.get(0))
            .unwrap()
    };
    assert_eq!([account("named"), account("cut"), account("odd")], ["alex@corp.example", "", ""]);
}

/// v36: which operation a correction belongs to used to be told only by its
/// key. Old corrections are recorded once, all under the first attempt; a
/// key that merely looks revised, or whose first attempt is gone, is not.
#[test]
fn v36_records_the_operation_of_old_corrections() {
    let db = Db::open_in_memory().unwrap();
    for (id, key) in [
        ("apr_1", "k"),
        ("apr_2", "k#retry-fix_a"),
        ("apr_3", "k#retry-fix_b#rev-2"),
        ("apr_4", "k#rev-2"),
        ("apr_5", "gone#retry-fix_c"),
    ] {
        db.conn()
            .execute(
                "INSERT INTO approvals(id, idempotency_key, kind, action_class, title, preview, payload, payload_hash, reasons, status, origin, created_at, expires_at)
                     VALUES(?1, ?2, 'connector_call', 'third_party_call', '', '', '{}', '', '[]', 'needs_review', 'chat:s1', '2026-12-01T00:00:00Z', '2026-12-02T00:00:00Z')",
                params![id, key],
            )
            .unwrap();
    }
    db.conn().execute("DROP TABLE approval_corrections", []).unwrap();
    let recorded = || -> Vec<(String, String, String)> {
        let conn = db.conn();
        let mut st = conn
            .prepare("SELECT approval_id, corrects_id, root_id FROM approval_corrections ORDER BY approval_id")
            .unwrap();
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    };
    let expected = ["apr_2", "apr_3"].map(|id| (id.to_string(), "apr_1".to_string(), "apr_1".to_string()));
    db.migrate().unwrap();
    assert_eq!(recorded(), expected);
    db.migrate().unwrap();
    assert_eq!(recorded(), expected);
}

/// v36: the root of an old correction is the first attempt in its first
/// version, also where the key names a revised version, a later revision
/// key, or where an early build recorded that one. A call proposed again
/// after the user found it never took effect is recorded too; one that only
/// took a superseded proposal's place is not.
#[test]
fn v36_names_old_operations_by_their_first_attempt() {
    let db = Db::open_in_memory().unwrap();
    let not_applied = "用户对账：未生效 not booked";
    for (id, key, status, note) in [
        ("apr_a", "a", "invalidated", "superseded"),
        ("apr_b", "b", "executed", ""),
        ("apr_c", "b#retry-fix_1", "needs_review", ""),
        ("apr_k1", "k", "failed", not_applied),
        ("apr_k2", "k#rev-2", "invalidated", "superseded"),
        ("apr_k3", "k#rev-3", "failed", not_applied),
        ("apr_k4", "k#rev-4", "executed", ""),
        ("apr_k5", "k#rev-4#retry-fix_2", "needs_review", ""),
        ("apr_s1", "s", "invalidated", "superseded"),
        ("apr_s2", "s#rev-2", "needs_review", ""),
    ] {
        db.conn()
            .execute(
                "INSERT INTO approvals(id, idempotency_key, kind, action_class, title, preview, payload, payload_hash, reasons, status, note, origin, created_at, expires_at)
                     VALUES(?1, ?2, 'connector_call', 'third_party_call', '', '', '{}', '', '[]', ?3, ?4, 'chat:s1', '2026-12-01T00:00:00Z', '2026-12-02T00:00:00Z')",
                params![id, key, status, note],
            )
            .unwrap();
    }
    db.conn()
        .execute(
            "INSERT INTO approval_revisions(approval_id, operation_id, version, previous_id, request_key, request_hash, created_at)
                 VALUES('apr_b', 'apr_a', 2, 'apr_a', 'r', 'h', '2026-12-01T00:00:00Z')",
            [],
        )
        .unwrap();
    let roots = || -> Vec<(String, String)> {
        let conn = db.conn();
        let mut st = conn
            .prepare("SELECT approval_id, root_id FROM approval_corrections ORDER BY approval_id")
            .unwrap();
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    };
    let expected = [
        ("apr_c", "apr_a"),
        ("apr_k2", "apr_k1"),
        ("apr_k3", "apr_k1"),
        ("apr_k4", "apr_k1"),
        ("apr_k5", "apr_k1"),
    ]
    .map(|(id, root)| (id.to_string(), root.to_string()));

    db.conn().execute("DROP TABLE approval_corrections", []).unwrap();
    db.migrate().unwrap();
    assert_eq!(roots(), expected);

    // As the early build left it: a wrong root, and one recorded on top.
    db.conn()
        .execute("UPDATE approval_corrections SET root_id = 'apr_b' WHERE approval_id = 'apr_c'", [])
        .unwrap();
    db.conn().execute("DELETE FROM approval_corrections WHERE approval_id = 'apr_k3'", []).unwrap();
    db.set_meta("approval_corrections_recorded_v2", "").unwrap();
    db.migrate().unwrap();
    assert_eq!(roots(), expected);
    db.migrate().unwrap();
    assert_eq!(roots(), expected);
}

/// v36: the entries of one conversation used to repeat an action on keys of
/// their own. They become one operation, with everything recorded under
/// either. Another conversation's, a declared separate operation, a plan
/// step's and a single entry's superseded proposal stay apart.
#[test]
fn v36_joins_what_the_entries_of_a_conversation_left_apart() {
    let db = Db::open_in_memory().unwrap();
    let not_applied = "用户对账：未生效 not booked";
    for (minute, (id, key, origin, status, note)) in [
        // The command line held the action first, then the API and a wake-up.
        ("apr_a1", "a", "chat:s1", "invalidated", "superseded"),
        ("apr_a2", "a#rev-2", "chat:s1", "failed", not_applied),
        ("apr_a3", "a#origin:api:s1", "api:s1", "executed", ""),
        ("apr_a4", "a#origin:api:s1#retry-fix_1", "api:s1", "needs_review", ""),
        ("apr_a5", "a#origin:wake:s1", "wake:s1", "pending", ""),
        ("apr_a6", "a#origin:chat:s2", "chat:s2", "needs_review", ""),
        ("apr_a7", "a#op:op_1", "chat:s1", "needs_review", ""),
        ("apr_a8", "a#step:plan:p1:s1:v1", "chat:s1", "needs_review", ""),
        // Another conversation held it first; only this one's are joined.
        ("apr_b1", "b", "chat:s9", "needs_review", ""),
        ("apr_b2", "b#origin:api:s1", "api:s1", "needs_review", ""),
        ("apr_b3", "b#origin:chat:s1", "chat:s1", "needs_review", ""),
        // One entry alone.
        ("apr_c1", "c", "chat:s9", "needs_review", ""),
        ("apr_c2", "c#origin:api:s1", "api:s1", "invalidated", "superseded"),
        ("apr_c3", "c#origin:api:s1#rev-2", "api:s1", "needs_review", ""),
    ]
    .into_iter()
    .enumerate()
    {
        db.conn()
            .execute(
                "INSERT INTO approvals(id, idempotency_key, kind, action_class, title, preview, payload, payload_hash, reasons, status, note, origin, created_at, expires_at)
                     VALUES(?1, ?2, 'connector_call', 'third_party_call', '', '', '{}', '', '[]', ?3, ?4, ?5, ?6, '2026-12-02T00:00:00Z')",
                params![id, key, status, note, origin, format!("2026-12-01T00:{minute:02}:00Z")],
            )
            .unwrap();
    }
    let roots = || -> Vec<(String, String)> {
        let conn = db.conn();
        let mut st = conn
            .prepare("SELECT approval_id, root_id FROM approval_corrections ORDER BY approval_id")
            .unwrap();
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    };
    let expected = [
        ("apr_a2", "apr_a1"),
        ("apr_a3", "apr_a1"),
        ("apr_a4", "apr_a1"),
        ("apr_a5", "apr_a1"),
        ("apr_b3", "apr_b2"),
    ]
    .map(|(id, root)| (id.to_string(), root.to_string()));

    // From before v36.
    db.conn().execute("DROP TABLE approval_corrections", []).unwrap();
    db.migrate().unwrap();
    assert_eq!(roots(), expected);
    // From an early v36 build, which had recorded the correction alone.
    db.conn().execute("DELETE FROM approval_corrections WHERE approval_id <> 'apr_a4'", []).unwrap();
    db.conn().execute("UPDATE approval_corrections SET root_id = 'apr_a3'", []).unwrap();
    db.conn().execute("DELETE FROM meta WHERE key = 'approval_corrections_recorded_v2'", []).unwrap();
    db.set_meta("approval_corrections_recorded_v1", "1").unwrap();
    db.migrate().unwrap();
    assert_eq!(roots(), expected);
    db.migrate().unwrap();
    assert_eq!(roots(), expected);
}
