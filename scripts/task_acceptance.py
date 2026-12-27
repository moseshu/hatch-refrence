#!/usr/bin/env python3
"""Summarise a hatch task run for acceptance and check what must hold.

Four numbers that are easily mistaken for one another are kept apart:

* model_calls      calls a task's worker made to a model (its budget),
* simulated_calls  calls the offline script answered in a model's place,
* provider usage   what this database logged per answered provider request,
* trap_requests    requests that reached the listener standing in for
                   everything the run must not contact.

`undetermined_calls` is the part of model_calls from before the split, of
which nobody can say what answered. It is never reported as provider usage.

An offline run (`--scripted`) is accepted only on complete evidence: a database
that holds that run and nothing else, and the log of a trap shown to be
recording by a probe request sent through it before the run. Without either
there is no verdict, whatever the numbers say.

The database is opened read-only. Exit status: 0 all checks hold, 1 a check
failed, 2 the input cannot be judged.
"""

import argparse
import json
from pathlib import Path
import sqlite3
import sys

SCHEMA = 34
OFFICE_KINDS = ("send_email", "create_event", "create_google_event")


class Unusable(Exception):
    """The evidence is missing or cannot be read: no verdict either way."""


def open_database(path):
    if not path.is_file():
        raise Unusable(f"no database at {path}")
    db = sqlite3.connect(f"{path.resolve().as_uri()}?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    try:
        row = db.execute("SELECT value FROM meta WHERE key = 'schema_version'").fetchone()
        version = int(row["value"]) if row else 0
    except (sqlite3.Error, ValueError) as error:
        raise Unusable(f"{path} is not a hatch database: {error}") from error
    if version < SCHEMA:
        raise Unusable(f"{path} has schema v{version}; open it once with a hatch of v{SCHEMA} or later")
    return db


def tasks(db):
    counts = """
        SELECT t.id, t.kind, t.status, t.blocked_kind, t.max_model_calls,
               COALESCE(SUM(u.model_calls), 0) AS model_calls,
               COALESCE(SUM(u.simulated_calls), 0) AS simulated_calls,
               COALESCE(SUM(u.undetermined_calls), 0) AS undetermined_calls
          FROM tasks t LEFT JOIN task_units u ON u.task_id = t.id
         GROUP BY t.id ORDER BY t.created_at, t.id"""
    found = {row["id"]: {**dict(row), "approvals": {}} for row in db.execute(counts)}
    linked = """
        SELECT l.task_id, a.kind, COUNT(*) AS n
          FROM task_approvals l JOIN approvals a ON a.id = l.approval_id
         GROUP BY l.task_id, a.kind ORDER BY a.kind"""
    for row in db.execute(linked):
        if row["task_id"] in found:
            found[row["task_id"]]["approvals"][row["kind"]] = row["n"]
    return found


def loose_office_approvals(db):
    """Mail and calendar proposals no task owns up to, whatever became of them."""
    marks = ",".join("?" * len(OFFICE_KINDS))
    query = f"""
        SELECT id, kind, status, origin FROM approvals
         WHERE kind IN ({marks}) AND id NOT IN (SELECT approval_id FROM task_approvals)
         ORDER BY created_at, id"""
    return [dict(row) for row in db.execute(query, OFFICE_KINDS)]


def provider_usage(db):
    query = """
        SELECT model, COUNT(*) AS requests, SUM(prompt_tokens) AS prompt_tokens,
               SUM(completion_tokens) AS completion_tokens, SUM(cached_tokens) AS cached_tokens
          FROM usage_log GROUP BY model ORDER BY model"""
    models = [dict(row) for row in db.execute(query)]
    return {"requests": sum(m["requests"] for m in models), "models": models}


def trap_requests(path, probe):
    """One non-empty line is one request; the probe is not one of the run's.
    No log is no evidence, not zero."""
    if path is None:
        return None
    try:
        lines = [line for line in path.read_text(encoding="utf-8", errors="replace").splitlines() if line.strip()]
    except OSError as error:
        raise Unusable(f"cannot read the trap log: {error}") from error
    if not probe:
        return len(lines)
    requests = [line for line in lines if probe not in line]
    if len(requests) == len(lines):
        raise Unusable(f"the probe {probe!r} is not in the trap log: nothing shows the trap was recording")
    return len(requests)


def require_offline_evidence(report, scripted, probe):
    others = sorted(set(report["tasks"]) - set(scripted))
    if others:
        raise Unusable(f"an offline run is judged in a database of its own; this one also holds {others}")
    if report["trap_requests"] is None:
        raise Unusable("an offline run needs --trap-log: without it nothing shows what it contacted")
    if not probe:
        raise Unusable("an offline run needs --trap-probe: an empty log alone does not show the trap was recording")


def judge(report, read_only, scripted, probe):
    """Every claim checked, as (claim, holds)."""
    known = report["tasks"]
    for task in [*read_only, *scripted]:
        if task not in known:
            raise Unusable(f"no task {task} in the database")
    if scripted:
        require_offline_evidence(report, scripted, probe)
    checks = []
    for task in read_only:
        office = {k: n for k, n in known[task]["approvals"].items() if k in OFFICE_KINDS}
        checks.append((f"{task}: a read-only task proposed no mail or event, found {office}", not office))
    if read_only:
        loose = report["loose_office_approvals"]
        ids = [a["id"] for a in loose]
        checks.append((f"no mail or event was proposed outside a task, found {ids}", not loose))
    for task in scripted:
        row = known[task]
        checks.append((f"{task}: no call counted as a model's, found {row['model_calls']}", row["model_calls"] == 0))
        checks.append((f"{task}: the script's calls are on record", row["simulated_calls"] > 0))
    if scripted:
        used = report["provider_usage"]["requests"]
        checks.append((f"every task ran offline, so no provider was used, found {used}", used == 0))
    if report["trap_requests"] is not None:
        checks.append((f"nothing reached the trap, found {report['trap_requests']}", report["trap_requests"] == 0))
    return checks


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--db", type=Path, required=True, help="the run's hatch.db")
    parser.add_argument("--trap-log", type=Path, help="requests that reached the trap, one per line")
    parser.add_argument("--trap-probe", metavar="TEXT",
                        help="text of the request sent through the trap before the run to show it records")
    parser.add_argument("--read-only", nargs="+", default=[], metavar="TASK",
                        help="tasks that may only read and report")
    parser.add_argument("--scripted", nargs="+", default=[], metavar="TASK",
                        help="every task of an offline run, all answered by the script")
    args = parser.parse_args(argv)
    try:
        db = open_database(args.db)
        try:
            report = {
                "tasks": tasks(db),
                "loose_office_approvals": loose_office_approvals(db),
                "provider_usage": provider_usage(db),
                "trap_requests": trap_requests(args.trap_log, args.trap_probe),
            }
        except sqlite3.Error as error:
            raise Unusable(f"cannot read {args.db}: {error}") from error
        finally:
            db.close()
        checks = judge(report, args.read_only, args.scripted, args.trap_probe)
    except Unusable as error:
        print(error, file=sys.stderr)
        return 2
    rows = report["tasks"].values()
    report["totals"] = {
        key: sum(row[key] for row in rows)
        for key in ("model_calls", "simulated_calls", "undetermined_calls")
    }
    report["checks"] = [{"claim": claim, "holds": holds} for claim, holds in checks]
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0 if all(holds for _, holds in checks) else 1


if __name__ == "__main__":
    sys.exit(main())
