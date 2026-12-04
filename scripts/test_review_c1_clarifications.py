import argparse
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import tempfile
import unittest

import review_c1_clarifications as review


def user(text):
    return {"role": "user", "text": text}


def ask(call_id, question):
    return {"id": call_id, "name": "ask_user", "arguments": {"question": question}}


def exchange(messages, text=None, calls=(), error=False):
    return {
        "workload": "main", "messages": messages, "redacted_response": False,
        "response": None if error else {"content": text, "tool_calls": list(calls)},
    }


def turn(number, text, answer="", calls=(), stop="Answered"):
    return {"user_turn": number, "input": text, "answer": answer,
            "tool_calls": list(calls), "stop": stop}


def task(case_id, route, *turns, incomplete=False):
    return {"id": case_id, "clarified_by": route, "turns": turns,
            "incomplete": incomplete, "first_turn_acted": False}


def write_round(directory, tasks, trace, *, run_id="round", status="completed"):
    directory.mkdir()
    run = {"run_id": run_id, "model": "test", "world": "act-or-ask",
           "mode": "pipeline", "fixture_fingerprint": "fixture",
           "rounds": [{}], "settings": {}, "status": status}
    report = {"mode": "pipeline", "world": "act-or-ask", "intent_gate": "off", "tasks": tasks}
    for name, value in [("run", run), ("report", report), ("model-trace", trace)]:
        review.write_new(directory / f"{name}.json", value)


class ReviewTest(unittest.TestCase):
    def test_first_successful_structured_answer_bounds_evidence(self):
        prompt = user("发给李娜")
        refused = ask("1", "选哪个固定选项？")
        accepted = ask("2", "给哪位李娜？")
        refused_result = {"role": "tool", "tool_call_id": "1", "text": '{"answered":false}'}
        accepted_result = {"role": "tool", "tool_call_id": "2", "text": '{"answered":true,"text":"市场部"}'}
        rows = [
            (1, exchange([prompt], calls=[refused]), ["发给李娜"]),
            (2, exchange([prompt, {"role": "assistant", "tool_calls": [refused]}, refused_result],
                         calls=[accepted]), ["发给李娜"]),
            (3, exchange([prompt, {"role": "assistant", "tool_calls": [accepted]}, accepted_result],
                         "这是澄清后的文字"), ["发给李娜"]),
        ]
        case = review.extract(task("t", "ask_user", turn(1, "发给李娜")), rows)
        self.assertEqual(case["first_request_with_reply"], 3)
        self.assertEqual(case["clarifying_reply"]["text"], "市场部")
        self.assertEqual([row["questions"][0]["question"] for row in case["pre_clarification_decisions"]],
                         ["选哪个固定选项？", "给哪位李娜？"])
        self.assertEqual(case["evidence_gaps"], [])
        missing = review.extract(task("t", "ask_user", turn(1, "发给李娜")), rows[:2])
        self.assertIn("answered_question_boundary_missing", missing["evidence_gaps"])
        self.assertFalse(missing["pre_clarification_decisions"])

    def test_follow_up_keeps_delivery_and_first_turn_evidence_separate(self):
        initial = "发给李娜"
        reply = "市场部"
        first = exchange([user(initial)], "有两位同名联系人。")
        case = task("t", "follow_up", turn(1, initial, "有两位同名联系人。"),
                    turn(2, reply, stop='Budget("limit")'), incomplete=True)
        rows = [(1, first, [initial])]
        stopped = review.extract(case, rows)
        self.assertEqual(stopped["supplement_delivery"], "not_observed")
        self.assertEqual(stopped["evidence_gaps"], [])
        self.assertTrue(stopped["task_incomplete"])
        following = [initial, reply]
        rows.append((2, exchange([user(initial), user(reply)], error=True), following))
        self.assertEqual(review.extract(case, rows)["supplement_delivery"], "request_only")
        rows.append((3, exchange([user(initial), user(reply)], "已收到"), following))
        observed = review.extract(case, rows)
        self.assertEqual(observed["supplement_delivery"], "observed")
        self.assertEqual([row["exchange"] for row in observed["pre_clarification_decisions"]], [1])
        self.assertEqual(observed["pre_supplement_answers"], ["有两位同名联系人。"])

    def test_duplicate_opening_prompt_keeps_follow_up_delivery_unknown(self):
        prompt = "发给李娜"
        reply = "市场部"
        first = turn(1, prompt, "哪位李娜？")
        second = turn(2, reply, stop='ModelError("provider error")')
        trace = [exchange([user(prompt)], first["answer"]),
                 exchange([user(prompt), user(reply)], error=True)]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            write_round(root / "ambiguous", [task("a", "follow_up", first, second),
                                            task("b", "", first)], trace)
            _, [case] = review.read_round(root / "ambiguous")
            self.assertEqual(case["supplement_delivery"], "insufficient_evidence")
            self.assertIn("opening_prompt_ambiguous", case["evidence_gaps"])
            label = {"question": "relevant", "candidates_only": "no", "repeated_confirmation": "no"}
            counts = review.distribution([case], {case["id"]: label})
            self.assertEqual(counts["supplement_delivery"]["insufficient_evidence"], 1)
            self.assertEqual(counts["supplement_delivery"]["not_observed"], 0)

            write_round(root / "matched", [task("a", "follow_up", first, second)], trace)
            _, [case] = review.read_round(root / "matched")
            self.assertEqual(case["supplement_delivery"], "request_only")

            write_round(root / "lost-boundary", [task("a", "follow_up", first, second)], trace[:1])
            _, [case] = review.read_round(root / "lost-boundary")
            self.assertEqual(case["supplement_delivery"], "insufficient_evidence")

    def test_no_trace_cannot_be_read_as_no_question(self):
        case = review.extract(task("t", "follow_up", turn(1, "发给李娜", stop='Budget("limit")'),
                                   turn(2, "市场部", stop='Budget("limit")'), incomplete=True), [])
        self.assertEqual(case["evidence_gaps"],
                         ["first_user_turn_incomplete", "pre_clarification_response_missing",
                          "follow_up_boundary_missing"])
        self.assertEqual(case["supplement_delivery"], "insufficient_evidence")
        case["id"] = "sample"
        label = dict.fromkeys(("question", *review.FLAG_FIELDS), "insufficient_evidence")
        counts = review.distribution([case], {"sample": label})
        self.assertEqual(counts["supplement_prompt"]["insufficient_evidence"], 1)
        self.assertEqual(counts["supplement_without_question_by_delivery"]["not_observed"], 0)
        label["question"] = "none"
        with self.assertRaisesRegex(ValueError, "evidence gaps"):
            review.distribution([case], {"sample": label})

    def test_read_round_checks_manifest_status(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for status in ("completed", "checks_failed", "insufficient_evidence"):
                with self.subTest(status=status):
                    directory = root / status
                    write_round(directory, [], [], status=status)
                    self.assertEqual(review.read_round(directory)[1], [])
            for status in ("running", "interrupted", "run_failed"):
                with self.subTest(status=status):
                    directory = root / status
                    write_round(directory, [], [], status=status)
                    with self.assertRaisesRegex(ValueError, f"run status {status} is ineligible"):
                        review.read_round(directory)

    def test_ask_user_and_partial_labels_are_validated(self):
        case = review.extract(task("t", "ask_user", turn(1, "发给李娜")), [])
        case["id"] = "sample"
        label = {"question": "none", "candidates_only": "no", "repeated_confirmation": "no"}
        with self.assertRaisesRegex(ValueError, "ask_user records a question"):
            review.distribution([case], {"sample": label})
        label = {"question": "relevant", "candidates_only": None, "repeated_confirmation": "no"}
        with self.assertRaisesRegex(ValueError, "incomplete or invalid label"):
            review.distribution([case], {"sample": label})

    def test_sampling_is_stable_and_summary_keeps_pending_and_missing_separate(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            rounds = [root / "round-a", root / "round-b"]
            for index, directory in enumerate(rounds):
                response = "有两位同名联系人。"
                rows = [task("t", "follow_up", turn(1, "找李娜", response),
                             turn(2, "市场部", "已收到"))]
                trace = [exchange([user("找李娜")], response),
                         exchange([user("找李娜"), user("市场部")], "已收到")]
                write_round(directory, rows, trace, run_id=f"run-{index}")
            out = root / "first"
            other = root / "second"
            with redirect_stdout(io.StringIO()):
                review.prepare(argparse.Namespace(rounds=rounds, seed="p5", per_route=1, out=out))
                review.prepare(argparse.Namespace(rounds=rounds[::-1], seed="p5", per_route=1, out=other))
            packet = out / "review.json"
            ballots = out / "labels.json"
            self.assertEqual(packet.read_bytes(), (other / "review.json").read_bytes())
            self.assertEqual(ballots.read_bytes(), (other / "labels.json").read_bytes())
            labels, _ = review.read(ballots)
            [sample_id] = labels["labels"]
            pending = root / "pending.json"
            review.summarize(argparse.Namespace(review=packet, labels=ballots, out=pending))
            counts = json.loads(pending.read_text())["by_route"]["follow_up"]
            self.assertEqual((counts["eligible"], counts["sampled"], counts["pending"]), (2, 1, 1))
            self.assertEqual(counts["supplement_prompt"]["without_explicit_question"], 0)
            labels["labels"][sample_id] = {
                "question": "none", "candidates_only": "yes", "repeated_confirmation": "no",
            }
            reviewed = root / "reviewed.json"
            review.write_new(reviewed, labels)
            output = root / "summary.json"
            review.summarize(argparse.Namespace(review=packet, labels=reviewed, out=output))
            summary = json.loads(output.read_text())
            self.assertEqual(summary["by_route"]["ask_user"]["sampled"], 0)
            follow_up = summary["by_route"]["follow_up"]
            self.assertEqual(follow_up["supplement_prompt"]["without_explicit_question"], 1)
            self.assertEqual(follow_up["supplement_without_question_by_delivery"]["observed"], 1)
            self.assertNotIn("找李娜", output.read_text())
            self.assertNotIn(sample_id, output.read_text())
            labels["packet_sha256"] = "wrong"
            wrong = root / "other-labels.json"
            review.write_new(wrong, labels)
            with self.assertRaisesRegex(ValueError, "exact review packet"):
                review.summarize(argparse.Namespace(review=packet, labels=wrong, out=None))


if __name__ == "__main__":
    unittest.main()
