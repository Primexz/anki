"""Optional synthetic fixture loader for newly initialized, disposable Anki instances."""

from contextlib import closing
import hashlib
import json
from pathlib import Path
import sqlite3
import sys
import time

from corpus import documents
from retrieval import canonical


def database(lab):
    # No arbitrary database input. Refuse external paths, hardlinks and live servers.
    root = Path(lab.temp.name).resolve()
    db = root / ".anki/data/anki.db"
    if (lab.process is not None or db != lab.home / "data/anki.db"
            or db.resolve(strict=True) != db or db.stat().st_nlink != 1):
        raise ValueError("Offline seeding requires a private stopped Anki instance")
    return db


def insert(conn, size, track):
    digest = hashlib.sha256()
    known = {}
    stamp = "2026-01-01T00:00:00.000000Z"
    conn.execute("PRAGMA foreign_keys=ON")
    conn.execute("BEGIN IMMEDIATE")
    for table in ("memories", "memory_revisions", "projects", "activity", "search_sections"):
        if conn.execute(f"SELECT 1 FROM {table} LIMIT 1").fetchone():
            raise ValueError("Offline fixtures require a newly initialized empty database")
    for position, (index, memory) in enumerate(documents(size)):
        digest.update(canonical([index, memory]))
        # IDs order by insertion position, independently of target labels.
        suffix = f"019b76da-a800-7000-8000-{position:012x}"
        mid = "mem_" + suffix
        if index in track:
            known[index] = mid
        memory.update(id=mid, tags=sorted(memory["tags"]), status="active", revision=1,
                      created_at=stamp, updated_at=stamp, created_by="owner", updated_by="owner")
        conn.execute(
            '''INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
               importance,status,revision,created_at,created_by,updated_at,updated_by)
               VALUES(:id,:title,:summary,:content,:kind,:project_id,:tags,:refs,
               :importance,:status,:revision,:created_at,:created_by,:updated_at,:updated_by)''',
            {**memory, "tags": json.dumps(memory["tags"]), "refs": json.dumps(memory["references"])},
        )
        conn.execute("INSERT INTO memory_revisions VALUES(?,1,?)", (mid, canonical(memory).decode()))
        conn.executemany("INSERT INTO memory_tags VALUES(?,?)", ((mid, t) for t in memory["tags"]))
        ref, = memory["references"]
        conn.execute("INSERT INTO memory_references(memory_id,ordinal,path,symbol) VALUES(?,0,?,?)",
                     (mid, ref["path"], ref["symbol"]))
        heading, _, body = memory["content"].partition("\n")
        if not heading.startswith("# ") or "\n#" in body:
            raise ValueError("Expected a single Markdown heading in fixture")
        conn.execute("INSERT INTO memory_sections VALUES(?,0,?,1,0,?)",
                     (mid, heading[2:], len(memory["content"].encode())))
        conn.execute(
            """INSERT INTO activity(id,actor,operation,resource_id,revision,created_at,details)
               VALUES(?,'owner','memories.create',?,1,?,'{}')""",
            ("evt_" + suffix, mid, stamp),
        )
    if len(set(known.values())) != len(track) or conn.execute("PRAGMA foreign_key_check").fetchone():
        raise ValueError("Invalid fixture IDs or foreign keys")
    conn.commit()
    return digest.hexdigest(), known


def seed_offline(lab, size, track):
    lab.stop()
    start = time.monotonic()
    with closing(sqlite3.connect(database(lab).as_uri() + "?mode=rw", uri=True)) as conn:
        digest, known = insert(conn, size, track)
    inserted = time.monotonic()
    print(f"Seeded {size} rows offline. Starting Anki to index them.", file=sys.stderr, flush=True)
    # Startup populates missing projections. Explicit reindex also exercises the rebuild path.
    lab.start(timeout=3600)
    populated = time.monotonic()
    print("Initial index ready. Requesting reindex.", file=sys.stderr, flush=True)
    result = lab.request("POST", "/admin/reindex", {}, timeout=3600)
    if result.get("ok") is not True:
        raise ValueError("Reindex failed")
    indexed = time.monotonic()
    lab.stop()
    with closing(sqlite3.connect(database(lab).as_uri() + "?mode=ro", uri=True)) as conn:
        counts = {
            "active_memories": conn.execute("SELECT count(*) FROM memories WHERE status='active'").fetchone()[0],
            "revisions": conn.execute("SELECT count(*) FROM memory_revisions").fetchone()[0],
            "indexed_memories": conn.execute("SELECT count(DISTINCT memory_id) FROM search_sections").fetchone()[0],
            "index_sections": conn.execute("SELECT count(*) FROM search_sections").fetchone()[0],
        }
    if list(counts.values()) != [size, size, size, 2 * size]:
        raise ValueError(f"Unexpected seed counts {counts}")
    print(f"Verified counts {counts}", file=sys.stderr, flush=True)
    lab.start(timeout=300)
    return digest, known, {
        "method": "offline-sqlite", "sqlite": sqlite3.sqlite_version, "counts": counts,
        "insert_seconds": round(inserted - start, 3),
        "initial_population_seconds": round(populated - inserted, 3),
        "reindex_seconds": round(indexed - populated, 3),
    }
