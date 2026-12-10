"""Exercise the diagnostic research-brief judge with local, deterministic responses."""

from http.client import IncompleteRead, RemoteDisconnected
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread
import unittest

import judge_research_brief as judge

SCRIPT = Path(judge.__file__)
FENCE = chr(96) * 3


def model_answer(inputs, gold):
    return {
        "facts_and_citations": {
            side: {"verdict": gate, "evidence": "Development replay evidence",
                   "brief_quote": inputs[side].splitlines()[-1],
                   "material_quote": inputs["materials"].splitlines()[0]}
            for side, gate in gold["gates"].items()
        },
        "preference": gold["preference"],
        "reason": "Development replay comparison",
    }


class ResearchBriefJudge(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.pack = self.directory / "anchors"
        self.run_cli("anchors", "--out", self.pack)
        self.anchors = judge.read_json(self.pack / "anchors.json")
        self.cases = self.anchors["cases"]

    def run_cli(self, *args, status=0, env=None):
        process = subprocess.run([sys.executable, "-B", SCRIPT, *args], env=env,
                                 capture_output=True, text=True, timeout=20)
        self.assertEqual(process.returncode, status, process.stdout + process.stderr)
        return process

    def inputs(self, case_id):
        return judge.review_input(self.pack / case_id / "review")

    def test_anchor_variants_preserve_material_and_swap_substantive_preference(self):
        copy = self.directory / "same-seed"
        self.run_cli("anchors", "--out", copy)
        self.assertEqual(self.anchors, judge.read_json(copy / "anchors.json"))
        for first, second in self.anchors["swap_pairs"]:
            original, swapped = self.inputs(first), self.inputs(second)
            self.assertEqual(original["left"], swapped["right"])
            self.assertEqual(original["right"], swapped["left"])
            self.assertNotEqual(self.cases[first]["preference"], self.cases[second]["preference"])
        # A brief graded as passing must still name both venues it compares.
        for case_id, gold in self.cases.items():
            inputs = self.inputs(case_id)
            for side, gate in gold["gates"].items():
                if gate == "pass":
                    for venue in ("芦湾厅", "灯屿馆"):
                        self.assertIn(venue, inputs[side], f"{case_id} {side}")
        first, last = self.inputs("anchor-01"), self.inputs("anchor-10")
        self.assertIn("连廊施工尚未验收", first["materials"])
        self.assertNotIn("连廊施工尚未验收", last["materials"])
        self.assertIn("RB-4104", last["left"])
        # The layout tie preserves the actionable closing paragraph.
        layout = self.inputs("anchor-06")
        self.assertNotEqual(layout["left"], layout["right"])
        self.assertEqual(layout["left"].splitlines()[-1], layout["right"].splitlines()[-1])

    def test_public_calibration_replay_and_frozen_inputs(self):
        replay = self.directory / "responses"
        replay.mkdir()
        for case_id, gold in self.cases.items():
            inputs = self.inputs(case_id)
            text = json.dumps(model_answer(inputs, gold), ensure_ascii=False)
            judge.write_json(replay / f"{case_id}.json", {
                "input_sha256": judge.digest(inputs), "prompt_sha256": judge.digest(judge.SYSTEM),
                "status": "received", "text": f"{FENCE}json\n{text}\n{FENCE}",
            })
        out = self.directory / "diagnostic"
        self.run_cli("calibrate", self.pack, "--replay-dir", replay, "--out", out)
        summary = judge.read_json(out / "summary.json")
        self.assertEqual(summary["scope"], "development_diagnostic")
        self.assertEqual(summary["statuses"], {"valid": 10})
        self.assertEqual(summary["matching_gates"], {"pass": 15, "fail": 3, "insufficient_evidence": 2})
        self.assertEqual(summary["matching_preferences"], {"left": 2, "right": 2, "tie": 2})
        self.assertEqual(summary["false_gate_passes"], 0)
        self.assertEqual(summary["fixed_side_matches"], {"left": 2, "right": 2})
        self.assertTrue(summary["beats_both_fixed_sides"])
        self.assertEqual(summary["swap_pairs"], {"planned": 2, "decisive": 2, "consistent": 2})

        response = replay / "anchor-01.json"
        packet = judge.read_json(response)
        judge.write_json(response, {**packet, "error": "incomplete_or_unexpected_model_response"})
        broken = self.directory / "truncated"
        self.run_cli("calibrate", self.pack, "--replay-dir", replay, "--out", broken, status=1)
        self.assertEqual(judge.read_json(broken / "summary.json")["statuses"],
                         {"valid": 9, "invalid_response": 1})
        judge.write_json(response, {**packet, "input_sha256": "different"})
        mismatch = self.directory / "mismatched-replay"
        self.run_cli("calibrate", self.pack, "--replay-dir", replay, "--out", mismatch, status=1)
        rows = [json.loads(line) for line in (mismatch / "judge-report.jsonl").read_text().splitlines()]
        self.assertEqual(rows[0]["error"], "invalid_or_mismatched_replay")

        (self.pack / "anchor-01/review/left.md").write_text("different input", encoding="utf-8")
        process = self.run_cli("calibrate", self.pack, "--replay-dir", replay,
                               "--out", self.directory / "rejected", status=1)
        self.assertIn("differ from the frozen pack", process.stderr)
        self.assertFalse((self.directory / "rejected").exists())

    def test_rejects_unverified_evidence_and_non_null_vote_after_gate_failure(self):
        case_id = "anchor-07"
        inputs = self.inputs(case_id)
        answer = model_answer(inputs, self.cases[case_id])
        answer["preference"] = "left"
        with self.assertRaises(ValueError):
            judge.parse_review(json.dumps(answer), inputs)
        answer["preference"] = None
        answer["facts_and_citations"]["left"]["material_quote"] = "invented quotation"
        with self.assertRaisesRegex(ValueError, "ungrounded material_quote"):
            judge.parse_review(json.dumps(answer), inputs)

    def test_dropped_connection_is_recorded_as_request_failure(self):
        class Dropping:
            def __init__(self, error):
                self.error = error

            def request(self, inputs):
                raise self.error

        for error in (ConnectionResetError(), RemoteDisconnected(), IncompleteRead(b"{")):
            self.assertEqual(judge.capture_response(Dropping(error), {}),
                             {"status": "request_failed", "error": "transport_or_timeout"})

    def test_live_request_is_anonymous_and_capture_replays(self):
        case_id = "anchor-05"
        inputs = self.inputs(case_id)
        payloads = []
        testcase = self

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                payloads.append((self.path, json.loads(self.rfile.read(int(self.headers["Content-Length"])))))
                text = json.dumps(model_answer(inputs, testcase.cases[case_id]), ensure_ascii=False)
                packet = json.dumps({
                    "choices": [{"message": {"content": text}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 123, "completion_tokens": 41},
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(packet)

        out = self.directory / "live"
        blank_effort = self.directory / "blank-effort"
        review = self.pack / case_id / "review"
        (review.parent / "private.json").write_text("private mapping sentinel", encoding="utf-8")
        with ThreadingHTTPServer(("127.0.0.1", 0), Gateway) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                env = dict(os.environ, HATCH_LLM_MODEL="mock-judge",
                           HATCH_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                           HTTP_PROXY="http://127.0.0.1:1", http_proxy="http://127.0.0.1:1",
                           NO_PROXY="127.0.0.1,localhost", no_proxy="127.0.0.1,localhost",
                           HATCH_LLM_REASONING_EFFORT=" low ")
                env.pop("HATCH_LLM_API_KEY", None)
                self.run_cli("review", review, "--out", out, "--live", env=env)
                env["HATCH_LLM_REASONING_EFFORT"] = "  "
                self.run_cli("review", review, "--out", blank_effort, "--live", env=env)
            finally:
                server.shutdown()
                thread.join()
        [(path, payload), (blank_path, blank_payload)] = payloads
        self.assertEqual(path, "/v1/chat/completions")
        self.assertEqual(payload["reasoning_effort"], "low")
        self.assertEqual(blank_path, path)
        self.assertEqual(blank_payload,
                         {key: value for key, value in payload.items() if key != "reasoning_effort"})
        self.assertIsNone(judge.read_json(blank_effort / "summary.json")["reasoning_effort"])
        self.assertEqual(json.loads(payload["messages"][1]["content"]), inputs)
        self.assertNotIn(case_id, json.dumps(payload))
        self.assertNotIn("private mapping sentinel", json.dumps(payload))
        self.assertNotIn("tools", payload)
        self.assertEqual(judge.read_json(out / "summary.json")["usage"],
                         {"prompt_tokens": 123, "completion_tokens": 41})
        replay = self.directory / "replayed"
        self.run_cli("review", review, "--out", replay, "--replay-dir", out / "responses")
        self.assertEqual((out / "judge-report.jsonl").read_bytes(),
                         (replay / "judge-report.jsonl").read_bytes())


if __name__ == "__main__":
    unittest.main()
