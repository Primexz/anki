"""Benchmark real Anki search over a temporary, deterministically seeded instance."""

import argparse
from collections import defaultdict
from dataclasses import asdict
import hashlib
import json
import math
from pathlib import Path
import platform
import sys
import time

from corpus import PAIRS, SIZES, VERSION, cases, documents

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from anki_lab import Instance


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":")).encode() + b"\n"


def load(size, lab, track=range(2 * PAIRS)):
    digest = hashlib.sha256()
    known = {}
    for count, (index, memory) in enumerate(documents(size), 1):
        digest.update(canonical([index, memory]))
        if lab:
            result = lab.request("POST", "/memories", memory)
            if result["title"] != memory["title"] or result["status"] != "active":
                raise ValueError(f"Bad receipt for document {index}")
            if index in track:
                known[index] = result["id"]
            if count % 10000 == 0:
                print(f"Inserted {count}/{size}", file=sys.stderr, flush=True)
    if lab and len(set(known.values())) != len(track):
        raise ValueError("Missing or repeated target/distractor IDs")
    return digest.hexdigest(), known


def percentiles(samples):
    times = sorted(samples)
    return {
        f"p{p}": round(times[math.ceil(p * len(times) / 100) - 1], 3)
        for p in (50, 90, 95, 99, 100)
    }


def metrics(rows):
    n = len(rows)
    ranks = [r["rank"] for r in rows if r["rank"] is not None]
    return {
        "queries": n,
        **{f"hit@{k}": sum(rank <= k for rank in ranks) / n for k in (1, 3, 5, 10)},
        "mrr@10": sum(1 / rank for rank in ranks) / n,
        "ndcg@10": sum(1 / math.log2(rank + 1) for rank in ranks) / n,
        "distractor_wins@10": sum(
            r["distractor_rank"] is not None and
            (r["rank"] is None or r["distractor_rank"] < r["rank"])
            for r in rows
        ) / n,
        "latency_ms": percentiles(r["ms"] for r in rows),
    }


def search(lab, case, semantic, known):
    body = {"query": case.query, "limit": 10, "budget": 2048,
            "semantic": semantic, "explain": True}
    start = time.perf_counter_ns()
    result = lab.request("POST", "/search", body, timeout=180)
    elapsed = (time.perf_counter_ns() - start) / 1e6
    hits = result["results"]
    positions = {hit["id"]: i for i, hit in enumerate(hits, 1)}
    if len(positions) != len(hits) or len(hits) > 10:
        raise ValueError("Repeated results or ignored limit")
    for hit in hits:
        channel = hit["explanation"]["semantic"]
        if channel != ("enabled" if semantic else "off"):
            raise ValueError(f"Unexpected semantic channel {channel!r}, refusing to score")
    return {"rank": positions.get(known[case.relevant]),
            "distractor_rank": positions.get(known[case.distractor]), "ms": elapsed}


def readiness_seconds(size, override=None):
    # Two sections per synthetic memory. Allow 50 ms per vector, including
    # queue pacing and inference, with a ten-minute floor for small runs.
    return max(600, math.ceil(size / 10)) if override is None else override


def enable_semantic(lab, size, timeout):
    status = lab.request("GET", "/admin/embeddings")
    for flag, action in (("installed", "install"), ("enabled", "enable")):
        if not status[flag]:
            lab.request("POST", "/admin/embeddings/" + action, {}, timeout=180)
            status = lab.request("GET", "/admin/embeddings")
    deadline = time.monotonic() + timeout
    poll_interval = min(30, max(0.5, size / 10_000))
    while status["pending"] > 0:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"Embeddings incomplete: {status}")
        time.sleep(min(poll_interval, remaining))
        status = lab.request("GET", "/admin/embeddings")
    if not status["enabled"] or not status["installed"] or status["vectors"] < size:
        raise ValueError("No semantic index")
    return status


def run(args):
    size = SIZES[args.size]
    queries = cases()[:args.queries]
    report = {
        "dataset": VERSION, "judgments": "synthetic, one intended target per query",
        "documents": size, "queries": len(queries),
        "queries_sha256": hashlib.sha256(b"".join(canonical(asdict(q)) for q in queries)).hexdigest(),
    }
    if args.check_data:
        report["documents_sha256"], _ = load(size, None)
        return report
    with Instance() as lab:
        if args.mode != "lexical" and not lab.request("GET", "/admin/embeddings")["available"]:
            raise RuntimeError("This binary lacks semantic support. Build with embeddings enabled.")
        report.update(
            binary_sha256=hashlib.sha256(lab.binary.read_bytes()).hexdigest(),
            version=lab.request("GET", "/status")["version"],
            python=platform.python_version(), machine=platform.machine(),
            platform=platform.system() + " " + platform.release(),
        )
        start = time.monotonic()
        report["documents_sha256"], known = load(size, lab)
        report["seed_seconds"] = round(time.monotonic() - start, 3)
        modes = ["lexical", "semantic"] if args.mode == "both" else [args.mode]
        if "semantic" in modes:
            start = time.monotonic()
            timeout = readiness_seconds(size, args.index_timeout)
            report["index_timeout_seconds"] = timeout
            report["embeddings"] = enable_semantic(lab, size, timeout)
            report["semantic_setup_seconds"] = round(time.monotonic() - start, 3)
        report.update(measure_searches(lab, known, queries, modes, args.repeats, args.raw))
    return report


def measure_searches(lab, known, queries, modes, repeats=1, raw=False):
    report = {
        "queries": len(queries), "repeats": repeats, "warmup_queries_per_mode": min(10, len(queries)),
        "queries_sha256": hashlib.sha256(b"".join(canonical(asdict(q)) for q in queries)).hexdigest(),
    }
    for mode in modes:
        for case in queries[:10]:
            search(lab, case, mode == "semantic", known)
    observations = defaultdict(list)
    for rep in range(repeats):
        for i, case in enumerate(queries):
            # Alternate first mode to balance warm page-cache effects.
            for mode in (modes if (i + rep) % 2 == 0 else modes[::-1]):
                row = search(lab, case, mode == "semantic", known)
                observations[mode].append({"case": i, "repeat": rep, "group": case.group, **row})
    report["results"] = {}
    for mode, rows in observations.items():
        groups = sorted({row["group"] for row in rows})
        report["results"][mode] = {
            "overall": metrics(rows),
            "groups": {g: metrics([r for r in rows if r["group"] == g]) for g in groups},
        }
        if raw:
            report["results"][mode]["observations"] = rows
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--size", type=str.lower, choices=SIZES, default="1k")
    parser.add_argument("--mode", choices=("both", "lexical", "semantic"), default="lexical",
                        help="semantic and both install the model into a temporary home")
    parser.add_argument("--queries", type=int, default=len(cases()), help="smoke subset, default 1000")
    parser.add_argument("--repeats", type=int, default=1)
    parser.add_argument("--index-timeout", type=int,
                        help="embedding readiness seconds, default max(600, documents / 10)")
    parser.add_argument("--raw", action="store_true", help="include per-query observations")
    parser.add_argument("--check-data", action="store_true", help="digest dataset only, no server or measurements")
    args = parser.parse_args()
    if (not 1 <= args.queries <= len(cases()) or args.repeats < 1
            or (args.index_timeout is not None and args.index_timeout < 1)):
        parser.error("Use 1–1000 queries and positive repeats and timeout")
    print(json.dumps(run(args), indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
