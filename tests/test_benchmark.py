"""Offline checks for the benchmark corpus and scoring. No binary required."""

from collections import Counter
from dataclasses import asdict
import hashlib
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "benchmarks"))
from corpus import SIZES, cases, documents
from retrieval import canonical, load, metrics, readiness_seconds


class BenchmarkTests(unittest.TestCase):
    def test_semantic_readiness_deadlines(self):
        self.assertEqual([readiness_seconds(s) for s in SIZES.values()],
                         [600, 1000, 10000, 100000])
        self.assertEqual(readiness_seconds(100_000, 30), 30)
        self.assertEqual(readiness_seconds(1_000, 3600), 3600)

    def test_deterministic_corpus_and_ground_truth(self):
        docs = dict(documents(SIZES["1k"]))
        self.assertEqual(len(docs), 1000)
        self.assertEqual(len({d["title"] for d in docs.values()}), len(docs))
        self.assertEqual(load(1000, None)[0],
                         "03ac22d899014863ec549aacb94456afc39885fb0c730dabc0b6f080c14b66ae")
        queries = cases()
        self.assertEqual(len({q.query for q in queries}), 1000)
        self.assertEqual(hashlib.sha256(b"".join(canonical(asdict(q)) for q in queries)).hexdigest(),
                         "ddb1f802866c1f1283e4d329c2d7d4a2423f1ecf4f52c05260957a270cfee119")
        self.assertEqual(Counter(q.group for q in queries),
                         {"identifier": 250, "keyword": 250, "paraphrase": 500})
        self.assertEqual(set(Counter(q.relevant for q in queries).values()), {2})
        for q in queries:
            target = docs[q.relevant]
            distractor = docs[q.distractor]
            self.assertEqual(target["title"].replace("production", "sandbox"), distractor["title"])
            self.assertNotEqual(target["summary"], distractor["summary"])
            if q.group == "identifier":
                self.assertEqual(q.query, target["references"][0]["symbol"])
            if q.group == "keyword":
                self.assertEqual(q.query, target["title"])

    def test_misses_count_against_recall_and_rank(self):
        rows = [
            {"rank": 2, "distractor_rank": 1, "ms": 5},
            {"rank": 1, "distractor_rank": None, "ms": 1},
            {"rank": 10, "distractor_rank": None, "ms": 10},
            {"rank": None, "distractor_rank": 3, "ms": 2},
        ]
        scores = metrics(rows)
        self.assertEqual(scores["hit@1"], 0.25)
        self.assertEqual(scores["hit@5"], 0.5)
        self.assertEqual(scores["hit@10"], 0.75)
        self.assertAlmostEqual(scores["mrr@10"], 0.4)
        self.assertAlmostEqual(scores["ndcg@10"], 0.480, places=3)
        self.assertEqual(scores["distractor_wins@10"], 0.5)
        self.assertEqual(scores["latency_ms"]["p50"], 2)
        self.assertEqual(scores["latency_ms"]["p95"], 10)
