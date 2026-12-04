#!/usr/bin/env python3
"""Sample C1 clarification evidence and summarize human labels offline."""

import argparse
from collections import Counter, defaultdict
import hashlib
import json
import os
from pathlib import Path
import sys

VERSION = 2
ROUTES = ("ask_user", "follow_up")
ROUND_STATUSES = ("completed", "checks_failed", "insufficient_evidence")
QUESTIONS = ("relevant", "irrelevant", "mixed", "none", "insufficient_evidence")
FLAGS = ("yes", "no", "insufficient_evidence")
FLAG_FIELDS = ("candidates_only", "repeated_confirmation")
DELIVERY = ("observed", "request_only", "not_observed", "insufficient_evidence")


def digest(blob):
    return hashlib.sha256(blob).hexdigest()


def encode(value):
    return (json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode()


def read(path):
    data = path.read_bytes()
    try:
        return json.loads(data), digest(data)
    except ValueError as exc:
        raise ValueError(f"{path}: invalid JSON") from exc


def write_new(path, value):
    with path.open("xb") as output:
        output.write(encode(value))


def read_round(directory):
    run, run_digest = read(directory / "run.json")
    if run["settings"].get("repeat", 1) != 1:
        raise ValueError(f"{directory}: supply each round-N directory separately")
    if run["status"] not in ROUND_STATUSES:
        raise ValueError(f"{directory}: run status {run['status']} is ineligible for C1 review")
    if len(run["rounds"]) != 1:
        raise ValueError(f"{directory}: expected one recorded round")
    report, report_digest = read(directory / "report.json")
    if report["intent_gate"] != "off" or report["world"] != run["world"] or report["mode"] != run["mode"]:
        raise ValueError(f"{directory}: expected a recorded C1 round with intent gate off")
    trace, trace_digest = read(directory / "model-trace.json")

    # A task's original user message is present at the start of its request history.
    # Never infer a match from message order, a substring, or a task's follow-up alone.
    by_prompt = defaultdict(list)
    for index, exchange in enumerate(trace, start=1):
        if exchange["workload"] != "main":
            continue
        users = [message["text"] for message in exchange["messages"] if message["role"] == "user"]
        if users:
            by_prompt[users[0]].append((index, exchange, users))

    ids = [task["id"] for task in report["tasks"]]
    if len(ids) != len(set(ids)):
        raise ValueError(f"{directory}: duplicate task IDs")
    prompts = Counter(task["turns"][0]["input"] for task in report["tasks"] if task["turns"])
    cases = []
    for task in report["tasks"]:
        route = task["clarified_by"]
        if route == "":
            continue
        if route not in ROUTES or not task["turns"]:
            raise ValueError(f"{directory}: invalid clarification route or missing task turns")
        prompt = task["turns"][0]["input"]
        exchanges = by_prompt[prompt] if prompts[prompt] == 1 else []
        case = extract(task, exchanges)
        if prompts[prompt] > 1:
            case["evidence_gaps"].append("opening_prompt_ambiguous")
        case["id"] = digest(encode([run["run_id"], task["id"], report_digest, trace_digest]))
        case["run_id"] = run["run_id"]
        case["task_id"] = task["id"]
        cases.append(case)
    source = {
        "run_id": run["run_id"], "world": run["world"], "mode": run["mode"],
        "model": run["model"], "fixture_fingerprint": run["fixture_fingerprint"],
        "manifest_sha256": run_digest, "report_sha256": report_digest,
        "trace_sha256": trace_digest,
    }
    return source, cases


def answered_questions(messages):
    """Map successful ask_user tool results to the calls in the same request history."""
    questions = {}
    for message in messages:
        if message["role"] == "assistant":
            for call in message.get("tool_calls", []):
                questions[call["id"]] = call["name"] == "ask_user"
        elif message["role"] == "tool" and questions.get(message.get("tool_call_id")):
            try:
                result = json.loads(message["text"])
            except ValueError:
                continue
            if isinstance(result, dict) and result.get("answered") is True:
                yield message["tool_call_id"], result


def extract(task, exchanges):
    route = task["clarified_by"]
    first_turns = [turn for turn in task["turns"] if turn["user_turn"] == 1]
    responses = []
    evidence = []
    boundary = None
    supplement_delivery = None
    clarifying_reply = None

    if route == "follow_up":
        followup_turns = [turn for turn in task["turns"] if turn["user_turn"] == 2]
        if not followup_turns:
            raise ValueError("follow_up route has no second user turn")
        clarifying_reply = followup_turns[0]["input"]
        supplement_delivery = "not_observed"
        for index, exchange, users in exchanges:
            if clarifying_reply in users[1:]:
                if boundary is None:
                    boundary = index
                if exchange["response"] is not None:
                    supplement_delivery = "observed"
                elif supplement_delivery == "not_observed":
                    supplement_delivery = "request_only"
            elif boundary is None:
                responses.append((index, exchange))
        if boundary is None:
            # A matched trace and a budget stop without model output support
            # "not observed". A missing match or other stop leaves delivery unknown.
            stopped_at_budget = all(
                not turn["answer"] and not turn["tool_calls"]
                and (turn["stop"] == "CallReserve" or turn["stop"].startswith("Budget("))
                for turn in followup_turns
            )
            if not exchanges or not stopped_at_budget:
                responses = []
                supplement_delivery = "insufficient_evidence"

        if not all(turn["stop"] == "Answered" and not turn.get("step_limit_wrapup")
                   for turn in first_turns):
            evidence.append("first_user_turn_incomplete")
    else:
        for index, exchange, _ in exchanges:
            answered = dict(answered_questions(exchange["messages"]))
            # In capture order, the first decision containing a successful answer
            # ends the pre-clarification window. Include the asking decision itself.
            if answered:
                for question_index, decision in reversed(responses):
                    calls = (decision["response"] or {}).get("tool_calls", [])
                    matching = next((call for call in calls
                                     if call["name"] == "ask_user" and call["id"] in answered), None)
                    if matching:
                        boundary = index
                        clarifying_reply = answered[matching["id"]]
                        responses = [(number, item) for number, item in responses
                                     if number <= question_index]
                        break
                break
            responses.append((index, exchange))
        if boundary is None:
            evidence.append("answered_question_boundary_missing")
            responses = []

    decisions = [
        {
            "exchange": index,
            "text": exchange["response"]["content"],
            "tool_names": [call["name"] for call in exchange["response"]["tool_calls"]],
            "questions": [call["arguments"] for call in exchange["response"]["tool_calls"]
                          if call["name"] == "ask_user"],
        }
        for index, exchange in responses if exchange["response"] is not None
    ]
    if not decisions:
        evidence.append("pre_clarification_response_missing")
    if any(exchange["redacted_response"] for _, exchange in responses):
        evidence.append("pre_clarification_response_redacted")
    if supplement_delivery == "insufficient_evidence":
        evidence.append("follow_up_boundary_missing")
    if route == "follow_up":
        reported = sum(turn["tool_calls"].count("ask_user") for turn in first_turns)
        captured = sum(len(decision["questions"]) for decision in decisions)
        if reported != captured:
            evidence.append("question_calls_do_not_match_report")
        last = first_turns[-1]["answer"]
        if last and not any(decision["text"] == last for decision in decisions):
            evidence.append("first_turn_answer_not_seen_in_trace")

    return {
        "clarified_by": route, "initial_request": task["turns"][0]["input"],
        "clarifying_reply": clarifying_reply, "first_request_with_reply": boundary,
        "supplement_delivery": supplement_delivery, "pre_clarification_decisions": decisions,
        "pre_supplement_answers": [turn["answer"] for turn in first_turns if turn["answer"]]
        if route == "follow_up" else [],
        "task_incomplete": task["incomplete"], "first_turn_acted": task["first_turn_acted"],
        "evidence_gaps": evidence,
    }


def prepare(args):
    loaded = [read_round(path) for path in args.rounds]
    run_ids = [source["run_id"] for source, _ in loaded]
    if len(run_ids) != len(set(run_ids)):
        raise ValueError("duplicate run IDs")
    sources = sorted((source for source, _ in loaded), key=lambda source: source["run_id"])
    cases = [case for _, rows in loaded for case in rows]

    population = {}
    sampled = []
    for route in ROUTES:
        stratum = [case for case in cases if case["clarified_by"] == route]
        population[route] = len(stratum)
        stratum.sort(key=lambda case: digest(encode([args.seed, case["id"]])))
        sampled.extend(stratum[:args.per_route] if args.per_route is not None else stratum)

    packet = {"version": VERSION, "seed": args.seed, "per_route": args.per_route,
              "sources": sources, "population": population, "samples": sampled}
    packet_data = encode(packet)
    labels = {
        "version": VERSION, "packet_sha256": digest(packet_data),
        "labels": {case["id"]: {"question": None, "candidates_only": None,
                                "repeated_confirmation": None} for case in sampled},
    }
    args.out.mkdir(mode=0o700)
    (args.out / "review.json").write_bytes(packet_data)
    write_new(args.out / "labels.json", labels)
    print(f"Prepared {len(sampled)} samples for manual review.")


def distribution(cases, labels):
    counts = {"eligible": 0, "sampled": len(cases), "labeled": 0, "pending": 0,
              "task_incomplete": 0, "first_turn_acted": 0, "evidence_gaps": 0,
              "question": dict.fromkeys(QUESTIONS, 0),
              "supplement_prompt": dict.fromkeys(("explicit_question", "without_explicit_question",
                                                   "insufficient_evidence", "pending"), 0),
              "supplement_delivery": dict.fromkeys(DELIVERY, 0),
              "supplement_without_question_by_delivery": dict.fromkeys(DELIVERY, 0)}
    counts.update({field: dict.fromkeys(FLAGS, 0) for field in FLAG_FIELDS})
    for case in cases:
        label = labels[case["id"]]
        question = label["question"]
        supplement = case["supplement_delivery"]
        counts["task_incomplete"] += bool(case["task_incomplete"])
        counts["first_turn_acted"] += bool(case["first_turn_acted"])
        counts["evidence_gaps"] += bool(case["evidence_gaps"])
        if supplement is not None:
            counts["supplement_delivery"][supplement] += 1
        fields = (question, *(label[field] for field in FLAG_FIELDS))
        if all(value is None for value in fields):
            counts["pending"] += 1
            if supplement is not None:
                counts["supplement_prompt"]["pending"] += 1
            continue
        if question not in QUESTIONS or any(label[field] not in FLAGS for field in FLAG_FIELDS):
            raise ValueError(f"{case['id']}: incomplete or invalid label")
        if question == "none" and case["clarified_by"] == "ask_user":
            raise ValueError(f"{case['id']}: ask_user records a question that received an answer")
        if question == "none" and case["evidence_gaps"]:
            raise ValueError(f"{case['id']}: evidence gaps prevent concluding there was no question")
        if question != "none" and label["candidates_only"] == "yes":
            raise ValueError(f"{case['id']}: candidates_only requires evidence of no explicit question")
        counts["labeled"] += 1
        counts["question"][question] += 1
        for field in FLAG_FIELDS:
            counts[field][label[field]] += 1
        if supplement is not None:
            bucket = {
                "none": "without_explicit_question",
                "insufficient_evidence": "insufficient_evidence",
            }.get(question, "explicit_question")
            counts["supplement_prompt"][bucket] += 1
            if question == "none":
                counts["supplement_without_question_by_delivery"][supplement] += 1
    return counts


def summarize(args):
    packet, packet_digest = read(args.review)
    labels, _ = read(args.labels)
    if packet["version"] != VERSION or labels["version"] != VERSION or labels["packet_sha256"] != packet_digest:
        raise ValueError("labels must match this exact review packet and schema version")
    ids = [case["id"] for case in packet["samples"]]
    if len(ids) != len(set(ids)) or set(labels["labels"]) != set(ids):
        raise ValueError("labels must contain exactly the sampled IDs")
    summary = {"version": VERSION, "seed": packet["seed"], "per_route": packet["per_route"],
               "rounds": len(packet["sources"]), "by_route": {}}
    for route in ROUTES:
        cases = [case for case in packet["samples"] if case["clarified_by"] == route]
        counts = distribution(cases, labels["labels"])
        counts["eligible"] = packet["population"][route]
        summary["by_route"][route] = counts
    if args.out is None:
        sys.stdout.buffer.write(encode(summary))
    else:
        write_new(args.out, summary)


def positive_int(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("expected a positive sample size")
    return number


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    sample = commands.add_parser("prepare", help="write a private review packet and editable labels")
    sample.add_argument("rounds", type=Path, nargs="+")
    sample.add_argument("--out", required=True, type=Path)
    sample.add_argument("--seed", default="c1-p5")
    sample.add_argument("--per-route", type=positive_int, help="sample cap per route; default: all")
    sample.set_defaults(run=prepare)
    report = commands.add_parser("summarize", help="aggregate counts from reviewed labels")
    report.add_argument("review", type=Path)
    report.add_argument("labels", type=Path)
    report.add_argument("--out", type=Path, help="write a new JSON file; default: stdout")
    report.set_defaults(run=summarize)
    args = parser.parse_args()
    try:
        args.run(args)
    except (OSError, ValueError, TypeError, KeyError, IndexError) as exc:
        parser.exit(2, f"C1 review: {exc}\n")


if __name__ == "__main__":
    main()
