#!/usr/bin/env python3
"""Prepare anonymous P4 research-brief pairs and resolve two reviewed ballots."""

import argparse
import hashlib
import json
import secrets
import sys
from pathlib import Path

WORLD = Path(__file__).resolve().parents[1] / "eval/worlds/research-brief"
SIDES = ("left", "right")
GATES = {"pass", "fail", "insufficient_evidence"}
PREFERENCES = {*SIDES, "tie", "insufficient_evidence"}


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


FINGERPRINT_VERSION = "v2"


def fixture_fingerprint(root=WORLD):
    """Same algorithm as hatch_eval::markers::fingerprint (v2).

    Every regular file counts, binary included: its POSIX relative path and the
    SHA-256 of its raw bytes, sorted, prefixed by the version and joined by
    U+001F. Links and special files are rejected, as on the Rust side.
    """
    files = []

    def walk(directory):
        for entry in directory.iterdir():
            if entry.is_symlink() or not (entry.is_dir() or entry.is_file()):
                raise ValueError(f"题包含链接或特殊文件：{entry}")
            if entry.is_dir():
                walk(entry)
            else:
                digest = hashlib.sha256(entry.read_bytes()).hexdigest()
                files.append((entry.relative_to(root).as_posix(), digest))

    walk(root)
    parts = [FINGERPRINT_VERSION]
    for name, digest in sorted(files):
        parts.extend((name, digest))
    joined = "\x1f".join(parts).encode("utf-8")
    return f"{FINGERPRINT_VERSION}:{hashlib.sha256(joined).hexdigest()}"


def fingerprint_version(fingerprint):
    version, sep, _ = fingerprint.partition(":")
    return version if sep else "v1"


def load_run(directory, fixture, required, artifact, max_chars):
    run = read_json(directory / "run.json")
    version = fingerprint_version(run["fixture_fingerprint"])
    if version != FINGERPRINT_VERSION:
        raise ValueError(f"运行使用 {version} 题包指纹，请用当前版本重新生成报告")
    if run["fixture_fingerprint"] != fixture or run["world"] != WORLD.name or run["heldout"]:
        raise ValueError("运行须来自当前开发夹具")
    if len(run["rounds"]) != 1 or run["settings"].get("repeat", 1) != 1:
        raise ValueError("请传入两份单轮目录。多轮运行请选择 round-N 子目录")
    if run["status"] != "completed":
        raise ValueError(f"{run['run_id']} 未通过硬检查或未完成（{run['status']}）")
    [round_] = run["rounds"]
    if set(round_["checks"]) != required or not all(
        round_["checks"][check] is True for check in required
    ) or round_.get("insufficient_evidence"):
        raise ValueError("硬检查记录缺失、失败或证据不足")
    brief = (directory / "artifacts" / artifact).read_bytes().decode("utf-8")
    if not 1 <= len(brief.strip()) <= max_chars:
        raise ValueError("归档简报为空或超过字符上限")
    return run, brief


def write_review(directory, pair_id, briefs, *, omit_material=None):
    directory.mkdir()
    [task] = read_json(WORLD / "operations.json")["tasks"]
    (directory / "任务.md").write_text(task["prompt"] + "\n", encoding="utf-8")
    materials = WORLD / "project/materials"
    (directory / "材料.md").write_text(
        "\n\n".join(path.read_text(encoding="utf-8") for path in sorted(materials.glob("*.md"))
                    if path.name != omit_material),
        encoding="utf-8",
    )
    (directory / "评审规则.md").write_bytes((WORLD / "review-guide.md").read_bytes())
    for side, brief in zip(SIDES, briefs, strict=True):
        (directory / f"{side}.md").write_text(brief, encoding="utf-8")
    write_json(directory / "ballot.json", {
        "pair_id": pair_id,
        "reviewer": "",
        "facts_and_citations": {side: {"verdict": "", "evidence": ""} for side in SIDES},
        "preference": None,
        "reason": "",
    })


def prepare(args):
    fixture = fixture_fingerprint()
    [task] = read_json(WORLD / "operations.json")["tasks"]
    [file_rule] = [check for check in task["checks"] if check["kind"] == "brief_file"]
    required = {rule["check"] for rule in read_json(WORLD / "capabilities.json")["tasks"][task["id"]]}
    artifact = Path(task["id"]) / file_rule["path"]
    loaded = [
        load_run(path, fixture, required, artifact, file_rule["max_chars"])
        for path in (args.baseline, args.candidate)
    ]
    runs = [run for run, _ in loaded]
    if runs[0]["run_id"] == runs[1]["run_id"] or runs[0]["mode"] != runs[1]["mode"]:
        raise ValueError("须使用两次独立运行，且运行模式须一致")
    budgets = ("max_calls", "max_tokens", "reasoning_effort", "recall")
    if any(runs[0]["settings"].get(key) != runs[1]["settings"].get(key) for key in budgets):
        raise ValueError("两次运行的预算、推理配置和召回模式须一致")

    pair_id = secrets.token_hex(8)
    order = ["baseline", "candidate"]
    secrets.SystemRandom().shuffle(order)
    by_label = dict(zip(("baseline", "candidate"), loaded))
    args.out.mkdir(mode=0o700)
    review = args.out / "review"
    write_review(review, pair_id, [by_label[label][1] for label in order])
    mapping = {}
    for side, label in zip(SIDES, order):
        run, _ = by_label[label]
        mapping[side] = {"label": label, "run_id": run["run_id"]}
    write_json(args.out / "private.json", {"pair_id": pair_id, "mapping": mapping})
    print(f"评审包已生成。仅分发 {review}")


def has_text(value):
    return isinstance(value, str) and bool(value.strip())


def review_vote(ballot, pair_id):
    if ballot["pair_id"] != pair_id or not has_text(ballot["reviewer"]):
        raise ValueError("票据须填写评审员编号并匹配本配对")
    gates = {}
    for side in SIDES:
        check = ballot["facts_and_citations"][side]
        if check["verdict"] not in GATES or not has_text(check["evidence"]):
            raise ValueError("每份正文须填写硬门槛判定和依据")
        gates[side] = check["verdict"]
    preference = ballot["preference"]
    if all(gate == "pass" for gate in gates.values()):
        if preference not in PREFERENCES or not has_text(ballot["reason"]):
            raise ValueError("两份正文均通过时须填写偏好和理由")
    elif preference is not None:
        raise ValueError("正文未同时通过，偏好须保留 null")
    return gates, preference


def resolve(args):
    private = read_json(args.pair / "private.json")
    ballots = [read_json(path) for path in args.ballots]
    (first_gates, first_vote), (second_gates, second_vote) = [
        review_vote(ballot, private["pair_id"]) for ballot in ballots
    ]
    if ballots[0]["reviewer"].strip() == ballots[1]["reviewer"].strip():
        raise ValueError("须使用两个独立评审员的票据")
    labels = {side: private["mapping"][side]["label"] for side in SIDES}
    gates = {
        labels[side]: first_gates[side] if first_gates[side] == second_gates[side]
        else "insufficient_evidence"
        for side in SIDES
    }
    if first_gates != second_gates:
        result = "insufficient_evidence"
    elif "fail" in gates.values():
        result = "hard_constraint_failed"
    elif "insufficient_evidence" in gates.values():
        result = "insufficient_evidence"
    else:
        result = first_vote if first_vote == second_vote else "insufficient_evidence"
    if result in SIDES:
        result = labels[result]
    print(json.dumps({
        "pair_id": private["pair_id"],
        "result": result,
        "facts_and_citations": gates,
        "votes": [first_vote, second_vote],
    }))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prepare_parser = commands.add_parser("prepare")
    prepare_parser.add_argument("baseline", type=Path)
    prepare_parser.add_argument("candidate", type=Path)
    prepare_parser.add_argument("--out", type=Path, required=True)
    prepare_parser.set_defaults(run=prepare)
    resolve_parser = commands.add_parser("resolve")
    resolve_parser.add_argument("pair", type=Path)
    resolve_parser.add_argument("ballots", type=Path, nargs=2)
    resolve_parser.set_defaults(run=resolve)
    args = parser.parse_args()
    try:
        args.run(args)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
