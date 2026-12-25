"""Checks for the interchange format and scorer, using generated fixtures only."""

import tempfile
from pathlib import Path
import unittest

import evaluate


class ScoringTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name) / "dataset"
        evaluate.export(self.directory, "1k")
        self.manifest, self.cases = evaluate.validate_dataset(self.directory)
        self.run = {
            "run": "R001",
            "documents_sha256": self.manifest["documents_sha256"],
            "questions_sha256": self.manifest["questions_sha256"],
            "rows": [
                {"case": i, "hits": [c.distractor, c.relevant], "ms": i}
                for i, c in enumerate(self.cases)
            ],
        }

    def test_baseline(self):
        result = evaluate.score(self.manifest, self.cases)
        self.assertEqual(result["metrics"]["overall"]["hit@10"], 0)
        self.assertNotIn("latency_ms", result["metrics"]["overall"])

    def test_rank_and_latency(self):
        result = evaluate.score(self.manifest, self.cases, self.run)["metrics"]
        self.assertEqual(result["overall"]["latency_ms"]["p100"], len(self.cases) - 1)
        for group in result.values():
            self.assertEqual(group["hit@1"], 0)
            self.assertEqual(group["hit@3"], 1)
            self.assertEqual(group["mrr@10"], 0.5)
            self.assertEqual(group["distractor_wins@10"], 1)

    def test_reject_bad_runs(self):
        rows = self.run["rows"]
        for patch in ({"case": 1}, {"hits": [2, 2]}, {"hits": [-1]}, {"hits": [True]},
                      {"hits": [1000]}, {"hits": list(range(11))}, {"ms": float("nan")}):
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                evaluate.score(self.manifest, self.cases, {
                    **self.run, "rows": [{**rows[0], **patch}] + rows[1:],
                })
        for patch in ({"rows": rows[1:]}, {"questions_sha256": "wrong"}, {"run": "name"}):
            with self.assertRaises(ValueError):
                evaluate.score(self.manifest, self.cases, {**self.run, **patch})

    def test_reject_modified_documents(self):
        (self.directory / "documents.jsonl").write_bytes(b"")
        with self.assertRaises(ValueError):
            evaluate.validate_dataset(self.directory)


if __name__ == "__main__":
    unittest.main()
