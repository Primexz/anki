"""Export QA inputs and score blinded retrieval runs. Python 3.10+, no network."""

import argparse
from dataclasses import asdict
import hashlib
import json
import math
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "benchmarks"))
import corpus


def encode(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":")).encode() + b"\n"


def write_rows(path, rows):
    digest = hashlib.sha256()
    with path.open("xb") as stream:
        for row in rows:
            data = encode(row)
            digest.update(data)
            stream.write(data)
    return digest.hexdigest()


def export(directory, scale):
    directory.mkdir()
    size = corpus.SIZES[scale]
    cases = corpus.cases()
    manifest = {
        "dataset": corpus.VERSION,
        "documents": size,
        "queries": len(cases),
        "documents_sha256": write_rows(directory / "documents.jsonl", corpus.documents(size)),
        "questions_sha256": write_rows(
            directory / "questions.jsonl",
            ({"case": index, "query": case.query} for index, case in enumerate(cases)),
        ),
        "queries_sha256": write_rows(directory / "judgments.jsonl", map(asdict, cases)),
    }
    (directory / "manifest.json").write_bytes(encode(manifest))
    return manifest


def validate_dataset(directory):
    manifest = json.loads((directory / "manifest.json").read_bytes())
    cases = corpus.cases()
    if (manifest["dataset"] != corpus.VERSION or manifest["documents"] not in corpus.SIZES.values()
            or manifest["queries"] != len(cases)):
        raise ValueError("Incompatible corpus version, scale or case count")
    for filename, key in (("documents", "documents"), ("questions", "questions"),
                          ("judgments", "queries")):
        digest = hashlib.sha256()
        with (directory / f"{filename}.jsonl").open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        if digest.hexdigest() != manifest[f"{key}_sha256"]:
            raise ValueError(f"{filename} digest mismatch")
    expected = hashlib.sha256(b"".join(encode(asdict(case)) for case in cases)).hexdigest()
    if expected != manifest["queries_sha256"]:
        raise ValueError("Judgments differ from the checked-out QA corpus")
    return manifest, cases


def metrics(rows):
    n = len(rows)
    ranks = [rank for rank, _, _ in rows if rank is not None]
    result = {
        "queries": n,
        **{f"hit@{k}": sum(rank <= k for rank in ranks) / n for k in (1, 3, 5, 10)},
        "mrr@10": sum(1 / rank for rank in ranks) / n,
        "ndcg@10": sum(1 / math.log2(rank + 1) for rank in ranks) / n,
        "distractor_wins@10": sum(
            other is not None and (rank is None or other < rank) for rank, other, _ in rows
        ) / n,
    }
    times = sorted(ms for _, _, ms in rows if ms is not None)
    if times:
        result["latency_ms"] = {
            f"p{p}": times[math.ceil(p * n / 100) - 1] for p in (50, 90, 95, 99, 100)
        }
    return result


def score(manifest, cases, run=None):
    if run is None:
        label = "no-memory"
        rows = [{"case": i, "hits": []} for i in range(len(cases))]
    else:
        if set(run) != {"run", "documents_sha256", "questions_sha256", "rows"}:
            raise ValueError("Unexpected run fields")
        label = run["run"]
        if not isinstance(label, str) or not re.fullmatch(r"R[0-9]{3}", label):
            raise ValueError("Use a blinded run code such as R031")
        for key in ("documents_sha256", "questions_sha256"):
            if run[key] != manifest[key]:
                raise ValueError(f"Run {key} mismatch")
        rows = run["rows"]
    if not isinstance(rows, list) or len(rows) != len(cases):
        raise ValueError("Exactly one row per question is required")
    seen = set()
    groups = {"overall": []}
    for row in rows:
        index, hits = row["case"], row["hits"]
        if set(row) - {"case", "hits", "ms"}:
            raise ValueError("Unexpected result fields")
        if type(index) is not int or index not in range(len(cases)) or index in seen:
            raise ValueError(f"Invalid or duplicate case {index}")
        seen.add(index)
        if (not isinstance(hits, list) or len(hits) > 10
                or any(type(i) is not int or not 0 <= i < manifest["documents"] for i in hits)
                or len(set(hits)) != len(hits)):
            raise ValueError(f"Invalid ranked document IDs for case {index}")
        ms = row.get("ms")
        if "ms" in row and (type(ms) not in (int, float) or not math.isfinite(ms) or ms < 0):
            raise ValueError(f"Invalid latency for case {index}")
        case = cases[index]
        positions = {doc: rank for rank, doc in enumerate(hits, 1)}
        item = positions.get(case.relevant), positions.get(case.distractor), ms
        groups["overall"].append(item)
        groups.setdefault(case.group, []).append(item)
    if len({"ms" in row for row in rows}) != 1:
        raise ValueError("Supply latency on all rows or none")
    return {"run": label, **manifest, "metrics": {k: metrics(v) for k, v in groups.items()}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prepare = commands.add_parser("export")
    prepare.add_argument("--size", type=str.lower, choices=corpus.SIZES, default="1k")
    prepare.add_argument("directory", type=Path)
    evaluate = commands.add_parser("score")
    evaluate.add_argument("directory", type=Path)
    mode = evaluate.add_mutually_exclusive_group(required=True)
    mode.add_argument("--no-memory", action="store_true")
    mode.add_argument("--run", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "export":
            result = export(args.directory, args.size)
        else:
            run = None if args.no_memory else json.loads(args.run.read_bytes())
            if not args.no_memory and not isinstance(run, dict):
                raise ValueError("Expected a JSON run object")
            result = score(*validate_dataset(args.directory), run)
    except (OSError, ValueError, KeyError, TypeError, OverflowError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
