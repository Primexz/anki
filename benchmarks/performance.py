"""Opt-in wall-clock timings for Anki operations against a populated server."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import http.client
import json
import platform
import random
import subprocess
import sys
import time

from corpus import PAIRS, SIZES, VERSION, cases
from retrieval import Instance, load, measure_searches, percentiles

SEED = 7391
PINNED = "Release checklist"
PROMPT = "SQLite checkpoint procedure"


def note(title, importance="normal"):
    return {"title": title, "kind": "note", "project_id": None, "importance": importance,
            "content": f"{title}. Follow the documented steps for this service."}


def measure(samples, action):
    times = []
    for i in range(samples):
        start = time.perf_counter_ns()
        action(i)
        times.append((time.perf_counter_ns() - start) / 1e6)
    return {"samples": samples, "latency_ms": percentiles(times)}


def hooks(lab, samples, provider):
    # Same session for both events. A normal note must still be available at prompt time.
    events = {"SessionStart": PINNED, "UserPromptSubmit": PROMPT}
    outcomes = {event: {"injected": 0, "empty": 0, "unexpected": 0, "error": 0} for event in events}
    timings = {event: [] for event in events}
    for i in range(samples):
        for event, expected in events.items():
            body = {"session_id": f"bench-{i}", "hook_event_name": event, "cwd": str(lab.work)}
            if event == "UserPromptSubmit":
                body["prompt"] = "Please review the SQLite checkpoint procedure"
            else:
                body["source"] = "startup"
            data = json.dumps(body)
            start = time.perf_counter_ns()
            try:
                result = lab.cli("hooks", "run", provider, stdin=data)
            except (AssertionError, subprocess.TimeoutExpired):
                outcomes[event]["error"] += 1
                continue
            finally:
                timings[event].append((time.perf_counter_ns() - start) / 1e6)
            if not result.stdout.strip():
                outcomes[event]["empty"] += 1
                continue
            try:
                output = json.loads(result.stdout)["hookSpecificOutput"]
                text = output["additionalContext"]
                valid = output["hookEventName"] == event and expected in text
                if event == "SessionStart":
                    valid &= PROMPT not in text
                outcomes[event]["injected" if valid else "unexpected"] += 1
            except (ValueError, KeyError, TypeError):
                outcomes[event]["error"] += 1
    return {
        event: {"samples": samples, "latency_ms": percentiles(timings[event]),
                "injection_rate": outcomes[event]["injected"] / samples, **outcomes[event]}
        for event in events
    }


def overlapping_write(lab):
    # Send the rebuild request first. Use a second connection for the write.
    # This proves client-side overlap only, independent of server lock timing.
    conn = http.client.HTTPConnection("127.0.0.1", lab.port, timeout=3600)
    headers = {"Authorization": f"Bearer {lab.owner}", "Content-Type": "application/json"}

    def write():
        time.sleep(0.01)
        started = time.perf_counter()
        result = lab.request("POST", "/memories", note("Reindexprobe"), timeout=3600,
                             expected=(200, 201, 409, 429, 503))
        return result, started, time.perf_counter()

    try:
        start = time.perf_counter()
        conn.request("POST", "/api/1.0/admin/reindex", "{}", headers)
        with ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(write)
            response = conn.getresponse()
            response.read()
            end = time.perf_counter()
            result, sent, received = future.result()
        if response.status != 200:
            raise RuntimeError(f"Reindex failed with HTTP {response.status}")
    finally:
        conn.close()
    found = False
    if "id" in result:
        search = lab.request("POST", "/search", {"query": "Reindexprobe"})
        found = any(hit["id"] == result["id"] for hit in search["results"])
    return {
        "reindex_ms": round((end - start) * 1000, 3),
        "create_ms": round((received - sent) * 1000, 3),
        "create_started_before_reindex_response": sent < end,
        "create_finished_before_reindex_response": received < end,
        "create_error": result.get("error", {}).get("code"),
        "created_record_searchable": found,
    }


def verify_update(lab, mid):
    path = "/memories/" + mid
    original = lab.request("GET", path)
    marker = "AnkiUpdateVerification"
    edited = lab.request("PATCH", path, {"title": marker}, revision=original["revision"])
    hits = lab.request("POST", "/search", {"query": marker})["results"]
    if (edited["revision"] != original["revision"] + 1 or not hits
            or hits[0]["id"] != mid or hits[0]["title"] != marker):
        raise ValueError("Seeded record did not update and reindex normally")
    restored = lab.request("POST", path + "/restore", {"revision": original["revision"]},
                           revision=edited["revision"])
    persisted = lab.request("GET", path)
    if (restored != persisted or restored["title"] != original["title"]
            or restored["revision"] != edited["revision"] + 1):
        raise ValueError("Historical restore failed")
    return {"updated_and_searchable": True, "restored": True}


def count_api(lab, size):
    path = "/memories?status=active&limit=500"
    count, cursor = 0, None
    while True:
        page = lab.request("GET", path + ("&cursor=" + cursor if cursor else ""))
        count += len(page["memories"])
        if not page["next_cursor"] or count > size:
            break
        if not page["memories"] or page["next_cursor"] == cursor:
            raise ValueError("Cursor did not advance")
        cursor = page["next_cursor"]
    if count != size:
        raise ValueError(f"Expected {size} active memories, got {count}")
    return count


def run(args):
    size = SIZES[args.size]
    # Sample logical indices across the entire corpus, independently of server IDs.
    selection = random.Random(SEED).sample(range(size), args.samples * 3)
    with Instance() as lab:
        digest = hashlib.sha256(lab.binary.read_bytes()).hexdigest()
        start = time.perf_counter()
        track = set(selection)
        if args.search:
            track.update(range(2 * PAIRS))
        if args.offline_seed:
            from offline import seed_offline
            checksum, known, seed_info = seed_offline(lab, size, track)
        else:
            checksum, known = load(size, lab, track)
            seed_info = {"method": "api", "counts": {"active_memories": count_api(lab, size)}}
        report = {
            "seeding": seed_info, "dataset": VERSION, "base_documents": size, "documents_sha256": checksum,
            "binary_sha256": digest, "seed": SEED, "provider": args.provider,
            "machine": platform.machine(), "platform": platform.platform(),
            "python": platform.python_version(), "seed_seconds": round(time.perf_counter() - start, 3),
            "version": lab.request("GET", "/status")["version"],
        }
        if args.search:
            report["retrieval"] = measure_searches(lab, known, cases(), ["lexical"])
            print("Finished lexical queries.", file=sys.stderr, flush=True)
        report["update_check"] = verify_update(lab, known[selection[0]])
        groups = [tuple(known[k] for k in selection[i:i+3]) for i in range(0, len(selection), 3)]
        for root, first, second in groups:
            for target in (first, second):
                lab.request("POST", "/relations", {
                    "source": root, "target": target, "relation": "related_to",
                })
        lab.request("POST", "/memories", note(PINNED, "pinned"))
        lab.request("POST", "/memories", note(PROMPT))
        lab.cli("token", "create", "performance", "--save")

        def restart(_):
            lab.stop()
            lab.start(timeout=300)

        def get(i):
            mid = groups[i][1]
            if lab.request("GET", "/memories/" + mid)["id"] != mid:
                raise ValueError("Wrong result for ID")

        def graph(i):
            root, first, second = groups[i]
            result = lab.request("GET", f"/graph?root={root}&limit=10")
            if {n["id"] for n in result["nodes"]} != {root, first, second} or len(result["edges"]) != 2:
                raise ValueError("Graph neighborhood mismatch")

        def create(i):
            title = f"Timed write {i}"
            if lab.request("POST", "/memories", note(title))["title"] != title:
                raise ValueError("Create failed")

        report["populated_restart"] = measure(args.restarts, restart)
        report["get_by_id"] = measure(args.samples, get)
        report["graph"] = measure(args.samples, graph)
        report["hooks"] = hooks(lab, args.samples, args.provider)
        report["create"] = measure(args.samples, create)
        if args.reindex:
            print("Probing create during reindex.", file=sys.stderr, flush=True)
            report["reindex_probe"] = overlapping_write(lab)
        if hashlib.sha256(lab.binary.read_bytes()).hexdigest() != digest:
            raise RuntimeError("Binary changed during measurement, rerun with a stable build")
        return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--size", type=str.lower, choices=SIZES, default="1k")
    parser.add_argument("--samples", type=int, default=100)
    parser.add_argument("--restarts", type=int, default=5)
    parser.add_argument("--provider", choices=("codex", "claude"), default="codex")
    parser.add_argument("--offline-seed", action="store_true",
                        help="seed fresh isolated DB with SQLite and rebuild using the server")
    parser.add_argument("--search", action="store_true", help="time all 1,000 lexical queries first")
    parser.add_argument("--reindex", action="store_true", help="probe one write during reindex")
    args = parser.parse_args()
    if not 1 <= args.samples <= SIZES[args.size] // 3 or args.restarts < 1:
        parser.error("Use positive counts and at most one sample per three documents")
    print(json.dumps(run(args), indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
