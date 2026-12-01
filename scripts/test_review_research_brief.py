"""Regression tests for the research-brief ballot resolver CLI."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("review_research_brief.py")


class ResolveBallots(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.pair = Path(self.directory.name)
        self.labels = ("candidate", "baseline")
        (self.pair / "private.json").write_text(json.dumps({
            "pair_id": "test-pair",
            "mapping": {
                side: {"label": label}
                for side, label in zip(("left", "right"), self.labels)
            },
        }))

    def ballot(self, reviewer, gates, preference=None):
        return {
            "pair_id": "test-pair",
            "reviewer": reviewer,
            "facts_and_citations": {
                side: {"verdict": gate, "evidence": "source excerpt"}
                for side, gate in zip(("left", "right"), gates)
            },
            "preference": preference,
            "reason": "decision impact" if preference else "",
        }

    def resolve(self, *ballots):
        files = []
        for index, ballot in enumerate(ballots):
            path = self.pair / f"ballot-{index}.json"
            path.write_text(json.dumps(ballot))
            files.append(path)
        return subprocess.run(
            [sys.executable, SCRIPT, "resolve", self.pair, *files],
            capture_output=True, text=True, check=False,
        )

    def test_hard_gates_retain_version_and_expose_disagreement(self):
        unknown = "insufficient_evidence"
        for first, second, expected_gates, expected_result in [
            (("fail", "pass"), ("fail", "pass"), ("fail", "pass"), "hard_constraint_failed"),
            (("pass", "fail"), ("pass", "fail"), ("pass", "fail"), "hard_constraint_failed"),
            (("fail", "pass"), ("pass", "fail"), (unknown, unknown), unknown),
            (("fail", "pass"), ("fail", unknown), ("fail", unknown), unknown),
            (("fail", unknown), ("fail", unknown), ("fail", unknown), "hard_constraint_failed"),
            (("pass", unknown), ("pass", unknown), ("pass", unknown), unknown),
        ]:
            with self.subTest(first=first, second=second):
                run = self.resolve(self.ballot("one", first), self.ballot("two", second))
                self.assertEqual(run.returncode, 0, run.stderr)
                result = json.loads(run.stdout)
                self.assertEqual(result["facts_and_citations"], dict(zip(self.labels, expected_gates)))
                self.assertEqual(result["result"], expected_result)

    def test_both_gate_passes_enable_preference(self):
        for first, second, expected in [
            ("left", "left", "candidate"),
            ("right", "right", "baseline"),
            ("tie", "tie", "tie"),
            ("left", "right", "insufficient_evidence"),
        ]:
            with self.subTest(first=first, second=second):
                run = self.resolve(
                    self.ballot("one", ("pass", "pass"), first),
                    self.ballot("two", ("pass", "pass"), second),
                )
                self.assertEqual(run.returncode, 0, run.stderr)
                self.assertEqual(json.loads(run.stdout)["result"], expected)

    def test_null_text_fields_return_validation_errors(self):
        for field, expected in [
            ("reviewer", "票据须填写评审员编号"),
            ("evidence", "每份正文须填写硬门槛"),
            ("reason", "两份正文均通过时须填写偏好和理由"),
        ]:
            with self.subTest(field=field):
                valid = self.ballot("one", ("pass", "pass"), "tie")
                invalid = self.ballot("two", ("pass", "pass"), "tie")
                if field == "evidence":
                    invalid["facts_and_citations"]["left"][field] = None
                else:
                    invalid[field] = None
                run = self.resolve(valid, invalid)
                self.assertEqual(run.returncode, 1)
                self.assertIn(expected, run.stderr)
                self.assertEqual(run.stderr.count("\n"), 1)


if __name__ == "__main__":
    unittest.main()
