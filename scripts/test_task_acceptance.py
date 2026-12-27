"""Check the acceptance summary against small databases with the real schema."""

import contextlib
import io
import json
from pathlib import Path
import re
import sqlite3
import tempfile
import unittest

import task_acceptance

STORE = Path(__file__).parent.parent / "crates/hatch-store/src"
NOW = "2026-01-05T09:00:00Z"


def schema():
    text = (STORE / "schema.rs").read_text(encoding="utf-8")
    return re.search(r'pub const SCHEMA: &str = r#"(.*?)"#', text, re.S).group(1)


class TaskAcceptance(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "hatch.db"
        self.trap = Path(directory.name) / "trap.log"
        self.trap.write_text("")
        self.db = sqlite3.connect(self.path, isolation_level=None)
        self.addCleanup(self.db.close)
        self.db.executescript(schema())
        self.db.execute("INSERT OR REPLACE INTO meta(key, value) VALUES('schema_version', '34')")
        self.task("live", model=5)
        self.task("offline", simulated=9)

    def insert(self, table, **values):
        """Insert a row, filling the required columns the test does not care about."""
        for _, name, kind, required, default, _ in self.db.execute(f"PRAGMA table_info({table})").fetchall():
            if required and default is None and name not in values:
                values[name] = 0 if kind == "INTEGER" else NOW
        marks = ",".join("?" * len(values))
        self.db.execute(f"INSERT INTO {table}({','.join(values)}) VALUES({marks})", tuple(values.values()))

    def task(self, name, model=0, simulated=0, undetermined=0):
        self.insert("tasks", id=name, kind="meeting-brief", title=name, owner="cli", status="done")
        self.insert("task_units", task_id=name, unit_seq=1, step_id="gather", calls_json="[]", status="done",
                    model_calls=model, simulated_calls=simulated, undetermined_calls=undetermined)

    def approval(self, name, kind, task=None, status="rejected"):
        self.insert("approvals", id=name, idempotency_key=name, kind=kind, status=status, origin="turn")
        if task:
            self.insert("task_approvals", task_id=task, approval_id=name, plan_version=0)

    def usage(self):
        self.insert("usage_log", workload="chat", model="m", prompt_tokens=10, completion_tokens=2, cached_tokens=1)

    def run_cli(self, *args, status=0):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = task_acceptance.main(["--db", str(self.path), *args])
        self.assertEqual(code, status, out.getvalue() + err.getvalue())
        return json.loads(out.getvalue()) if status != 2 else err.getvalue()

    def test_the_four_counts_are_reported_apart(self):
        self.usage()
        self.task("old", model=3, undetermined=3)
        report = self.run_cli("--trap-log", str(self.trap), "--read-only", "live")
        self.assertEqual(report["totals"], {"model_calls": 8, "simulated_calls": 9, "undetermined_calls": 3})
        self.assertEqual(report["tasks"]["offline"]["model_calls"], 0)
        self.assertEqual(report["provider_usage"]["requests"], 1)
        self.assertEqual(report["provider_usage"]["models"][0]["prompt_tokens"], 10)
        self.assertEqual(report["trap_requests"], 0)

    def test_a_read_only_task_may_not_have_proposed_even_what_was_rejected(self):
        self.approval("a1", "fs_write", "live", status="executed")
        self.run_cli("--read-only", "live")
        for kind in task_acceptance.OFFICE_KINDS:
            with self.subTest(kind):
                self.approval(kind, kind, "live")
                self.run_cli("--read-only", "live", status=1)
                self.run_cli("--read-only", "offline")
                self.db.execute("DELETE FROM task_approvals WHERE approval_id = ?", (kind,))
                self.db.execute("DELETE FROM approvals WHERE id = ?", (kind,))

    def test_a_proposal_no_task_owns_fails_a_read_only_run(self):
        self.approval("stray", "send_email", status="pending")
        report = self.run_cli("--read-only", "live", status=1)
        self.assertEqual([a["id"] for a in report["loose_office_approvals"]], ["stray"])
        self.run_cli()

    def remove(self, task):
        self.db.execute("DELETE FROM task_units WHERE task_id = ?", (task,))
        self.db.execute("DELETE FROM tasks WHERE id = ?", (task,))

    def offline(self, *tasks, status=0):
        self.trap.write_text("GET /probe-7\n" + self.trap.read_text())
        return self.run_cli("--scripted", *tasks, "--trap-log", str(self.trap),
                            "--trap-probe", "probe-7", status=status)

    def test_an_offline_run_used_no_model_and_reached_nothing(self):
        self.remove("live")
        self.assertEqual(self.offline("offline")["trap_requests"], 0)
        self.task("called", model=1, simulated=1)
        self.offline("offline", "called", status=1)
        self.remove("called")
        self.usage()
        self.offline("offline", status=1)
        self.db.execute("DELETE FROM usage_log")
        self.trap.write_text("CONNECT api.example\n")
        self.offline("offline", status=1)

    def test_an_offline_run_without_full_evidence_has_no_verdict(self):
        log = ["--trap-log", str(self.trap)]
        self.trap.write_text("GET /probe-7\n")
        shared = self.run_cli("--scripted", "offline", *log, "--trap-probe", "probe-7", status=2)
        self.assertIn("live", shared)
        self.remove("live")
        self.assertIn("--trap-log", self.run_cli("--scripted", "offline", status=2))
        self.assertIn("--trap-probe", self.run_cli("--scripted", "offline", *log, status=2))
        self.trap.write_text("")
        self.assertIn("recording", self.run_cli(
            "--scripted", "offline", *log, "--trap-probe", "probe-7", status=2))

    def test_a_request_to_the_trap_fails_and_no_log_is_not_zero(self):
        self.assertIsNone(self.run_cli()["trap_requests"])
        self.trap.write_text("GET /a\n\nPOST /b\n")
        self.assertEqual(self.run_cli("--trap-log", str(self.trap), status=1)["trap_requests"], 2)
        self.trap.unlink()
        self.run_cli("--trap-log", str(self.trap), status=2)

    def test_what_cannot_be_judged_is_no_pass(self):
        self.assertIn("no task gone", self.run_cli("--read-only", "gone", status=2))
        self.db.execute("UPDATE meta SET value = '32' WHERE key = 'schema_version'")
        self.assertIn("v32", self.run_cli(status=2))
        self.path = self.path.with_name("absent.db")
        self.run_cli(status=2)
        self.assertFalse(self.path.exists())


class CallCountMigration(unittest.TestCase):
    """The v33 upgrade, run as written in the store, over old counts."""

    def test_only_what_the_records_prove_is_moved(self):
        db = sqlite3.connect(":memory:", isolation_level=None)
        self.addCleanup(db.close)
        db.executescript("""
            CREATE TABLE task_units(task_id TEXT, step_id TEXT, calls_json TEXT, model_calls INTEGER);
            CREATE TABLE task_run_params(task_id TEXT, params_json TEXT);""")
        script_batch = '[{"id":"c-cal"},{"id":"c-mail"}]'
        for task, params, step, calls in [
            ("scripted", '{"driver":"scripted"}', "triage", "[]"),
            ("live", '{"driver":"live"}', "gather", script_batch),
            ("no-driver", '{"world":"/w"}', "triage", "[]"),
            ("no-driver-script-ids", '{"world":"/w"}', "gather", script_batch),
            ("no-params", None, "gather", "[]"),
            ("reserved", '{"world":"/w"}', "gather", script_batch),
        ]:
            db.execute("INSERT INTO task_units VALUES(?,?,?,4)", (task, step, calls))
            if params:
                db.execute("INSERT INTO task_run_params VALUES(?,?)", (task, params))
        db.execute("INSERT INTO task_units VALUES('reserved','usage','[]',2)")
        source = (STORE / "lib.rs").read_text(encoding="utf-8")
        upgrades = re.findall(r'r#"(ALTER TABLE task_units ADD COLUMN (?:simulated|undetermined)_calls.*?)"#', source, re.S)
        self.assertEqual(len(upgrades), 2)
        for sql in upgrades:
            db.executescript(sql)
        got = {row[0]: row[1:] for row in db.execute(
            "SELECT task_id, SUM(model_calls), SUM(simulated_calls), SUM(undetermined_calls)"
            " FROM task_units GROUP BY task_id")}
        self.assertEqual(got, {
            "scripted": (0, 4, 0),
            "live": (4, 0, 0),
            "no-driver": (4, 0, 4),
            "no-driver-script-ids": (0, 4, 0),
            "no-params": (4, 0, 4),
            "reserved": (6, 0, 4),
        })


if __name__ == "__main__":
    unittest.main()
