"""Regression tests for the research-brief ballot resolver CLI."""

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("review_research_brief.py")
REPO = SCRIPT.resolve().parents[1]
_SPEC = importlib.util.spec_from_file_location("review_research_brief", SCRIPT)
review = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(review)
# Same vector as hatch_eval::markers::tests::fingerprint_matches_the_cross_language_vector.
VECTOR = "v2:5b82883acdd1ea6fa1a5bf0046f0804a20030856e32d1895bae18d1f966c1a77"


def hatch_binary():
    configured = os.environ.get("HATCH_BIN")
    if configured:
        return Path(configured)
    built = REPO / "target/debug/hatch"
    return built if built.is_file() else None


class FixtureFingerprint(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        (self.root / "sub").mkdir()
        (self.root / "a.txt").write_bytes(b"hello\n")
        (self.root / "sub/b.bin").write_bytes(b"\xff\x00\x80")

    def test_matches_the_rust_vector_including_binary_files(self):
        self.assertEqual(review.fixture_fingerprint(self.root), VECTOR)
        (self.root / "sub/b.bin").write_bytes(b"\xff\x00\x81")
        self.assertNotEqual(review.fixture_fingerprint(self.root), VECTOR)

    def test_rejects_links_like_the_rust_side(self):
        (self.root / "link").symlink_to(self.root / "a.txt")
        with self.assertRaises(ValueError):
            review.fixture_fingerprint(self.root)

    def test_legacy_runs_are_refused_with_a_version_message(self):
        self.assertEqual(review.fingerprint_version("deadbeef"), "v1")
        run = self.root / "run"
        run.mkdir()
        (run / "run.json").write_text(json.dumps({"fixture_fingerprint": "deadbeef"}))
        with self.assertRaisesRegex(ValueError, "v1"):
            review.load_run(run, VECTOR, set(), Path("x"), 1)


@unittest.skipUnless(hatch_binary(), "set HATCH_BIN or build target/debug/hatch")
class RealReportsToPrepare(unittest.TestCase):
    """Two offline research-brief runs from the real CLI must enter prepare."""

    def test_pipeline_reports_are_accepted_by_prepare(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            runs = []
            for name in ("baseline", "candidate"):
                out = root / name
                subprocess.run(
                    [hatch_binary(), "--home", root / "home", "eval",
                     "--world", "eval/worlds/research-brief", "--out", out],
                    cwd=REPO, capture_output=True, text=True, check=True,
                )
                runs.append(out)
            result = subprocess.run(
                [sys.executable, SCRIPT, "prepare", *runs, "--out", root / "pair"],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((root / "pair/review/ballot.json").is_file())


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
