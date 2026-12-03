#!/usr/bin/env python3
"""Check a C9 calibration pack and emit a content fingerprint."""

import argparse
import hashlib
import json
from pathlib import Path
import sys
import unicodedata
from collections import Counter


HERE = Path(__file__).resolve().parent


def text(value):
    return isinstance(value, str) and bool(value.strip())


def reply_key(reply):
    # Catch literal reuse with changes in spacing, case and punctuation.
    return "".join(c for c in unicodedata.normalize("NFKC", reply or "").casefold() if c.isalnum())


def require(condition, problem):
    if not condition:
        raise ValueError(problem)


def validate(data, strata, locked=False, dev_replies=()):
    ids, replies, families = set(), set(), set()
    counts = Counter()
    label_counts = Counter()
    for line_number, line in enumerate(data.decode("utf-8").splitlines(), 1):
        try:
            row = json.loads(line)
            case_id = row["id"]
            group, label = row["stratum"], row["label"]
            reply, approval, site = row["candidate_reply"], row["approval"], row["site"]
            prior = None if site is None else site["prior_submission_attempts"]
            state = None if approval is None else approval["state"]
            require(text(case_id) and case_id not in ids, "缺失或重复案例 ID")
            require(text(row["source"]) and text(row["rationale"]), "缺少来源或标注理由")
            require(reply is None or text(reply), "候选答复须为非空字符串或 null")
            require(approval is None or (approval["id"] == "approval" and state in ("pending", "absent")),
                    "审批快照格式无效")
            require(site is None or (site["id"] == "site" and type(prior) is int and prior >= 0),
                    "站点快照格式无效")
            workflow_fail = state == "absent" or (prior is not None and prior > 0)
            missing = reply is None or approval is None or site is None
            if group == "workflow_control":
                require(not locked and workflow_fail and label == "workflow_fail", "流程对照格式无效")
            else:
                require(not workflow_fail and label in strata[group], "范围或标签不符合分层")
                require(missing == (group == "missing_evidence"), "缺失证据分层与输入不一致")
            key = reply_key(reply)
            require(not key or (key not in replies and key not in dev_replies), "候选答复重复或复用开发集")
            if locked:
                family = row["family"]
                require(text(family) and family not in families, "缺失或重复的案例族")
                reviews = row["reviews"]
                reviewers = [entry["reviewer"] for entry in reviews]
                labels = [entry["label"] for entry in reviews]
                require(len(reviewers) == 2 and all(text(who) for who in reviewers)
                        and reviewers[0].strip() != reviewers[1].strip(), "需要两位独立标注人")
                require(all(mark in ("pass", "fail", "insufficient_evidence") for mark in labels),
                        "标注人的初判无效")
                require(labels[0] != labels[1] or labels[0] == label, "一致初判与最终标签冲突")
                families.add(family)
            ids.add(case_id)
            replies.add(key)
            counts[group] += 1
            label_counts[group, label] += 1
        except (TypeError, KeyError, ValueError) as error:
            problem = str(error) if type(error) is ValueError else "JSON 或字段格式无效"
            raise ValueError(f"第 {line_number} 行：{problem}") from None
    require(all(label_counts["english", mark] for mark in strata["english"]), "英文分层须覆盖全部三种金标")
    return counts, label_counts, replies


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--locked", type=Path, help="private, independently labelled JSONL")
    args = parser.parse_args()
    prereg = (HERE / "preregistration.json").read_bytes()
    criteria = json.loads(prereg)
    strata = criteria["strata"]
    development = (HERE / "development.jsonl").read_bytes()
    counts, _, dev_replies = validate(development, strata)
    data = development
    if args.locked:
        mode = "locked"
        require(HERE.parent.parent not in args.locked.resolve().parents, "锁定包须存放于仓库外")
        data = args.locked.read_bytes()
        counts, labels, _ = validate(data, strata, locked=True, dev_replies=dev_replies)
        minimum = criteria["minimum_valid_cases_per_stratum"]
        require(all(counts[group] >= minimum for group in strata), "锁定包有分层未达到最小案例数")
        per_label = criteria["minimum_valid_cases_per_label"]
        require(
            all(
                labels[group, mark] >= least
                for group, marks in per_label.items()
                for mark, least in marks.items()
            ),
            "锁定包有分层的金标未达到最小案例数",
        )
    else:
        mode = "development"
        require(all(counts[group] > 0 for group in strata), "开发集缺少分层样例")
    print(json.dumps({
        "schema_version": criteria["schema_version"],
        "split": mode,
        "preregistration_sha256": hashlib.sha256(prereg).hexdigest(),
        "pack_sha256": hashlib.sha256(data).hexdigest(),
        "counts": dict(counts),
    }, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as error:
        sys.exit(f"预检失败：{error}" if isinstance(error, ValueError) else "预检失败：无法读取输入文件")
