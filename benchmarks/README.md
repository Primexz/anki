# Retrieval benchmarks

**At 100k memories, lexical search missed the 90% Hit@5 target.** All 250 misses were paraphrases. Hit@5 counts queries with the correct procedure in the top five.

| Memories and search mode | Hit@5 | Paraphrase Hit@5 | Search p95 |
|---|---:|---:|---:|
| 1k lexical | 65.0% | 30.0% | 4.933 ms |
| 1k hybrid with local BGE | 95.7% | 91.4% | 20.519 ms |
| 100k lexical, [baseline](reports/initial.json) | 75.0% | 50.0% | 5.825 ms |
| 100k lexical, follow-up | 75.0% | 50.0% | 22.221 ms |

Each run used 1,000 synthetic queries on a shared Apple M1. The paired 1k run alternated modes on one build before retrieval cache changes. Hybrid search improved ranking but increased latency. The 100k runs used different binaries and tested lexical search alone. These results cannot predict agent task success.

Both 100k runs missed the 2 s restart target. From shutdown through authenticated readiness, p95 was 3.08 s over 20 restarts and 7.48 s over 100.

One baseline write took **487.499 s** during a 487.213 s rebuild. A separate 1k write returned HTTP 503 `reindexing`. Retrying after the rebuild with the same UUID succeeded without duplication. That retry remains unverified at 100k.

## Reproduce

Use Python 3.10+ and a [release build](../CONTRIBUTING.md#build-from-source) from the repository root. Tests use temporary homes. The 100k fixture bypasses API ingestion and needs SQLite STRICT and JSON support.

```sh
export ANKI_BIN="$PWD/target/release/anki-full"
python3 -B benchmarks/retrieval.py --size 1k --mode lexical
python3 -B benchmarks/performance.py --size 100k --samples 100 --restarts 20 \
  --search --offline-seed --reindex
```

For paired runs, use `--mode both`. This requires embedding support and may download BGE.
