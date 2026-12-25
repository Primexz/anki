//! Opt-in benchmarks for HNSW recall, SQLite vector scans and cache performance.
use super::*;
use anki_embeddings::{DIM, MODEL, QueryVector};
use hnsw::{Hnsw, Params, Searcher};
use rand_pcg::Pcg64;
use space::{Metric, Neighbor};
use std::time::{Duration, Instant};

const K: usize = 10;
const N: usize = 10_000;
type Point = [f32; DIM];

// Independent mixtures of two topic directions and per-point noise. Queries
// use a disjoint PRNG stream and never look up indexed points by construction.
struct Noise(u64);
impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn sample(&mut self) -> f32 {
        ((self.next() >> 40) as f32 / 8388608.) - 1.
    }
}
fn point_stream(seed: u64) -> impl Iterator<Item = (u64, Point)> {
    let mut basis = Noise(0xe4cc2a17);
    let topics: Vec<Point> = (0..96)
        .map(|_| std::array::from_fn(|_| basis.sample()))
        .collect();
    let mut rng = Noise(seed);
    std::iter::repeat_with(move || {
        let state = rng.0;
        let a = &topics[rng.next() as usize % topics.len()];
        let b = &topics[rng.next() as usize % topics.len()];
        let mut point: Point = std::array::from_fn(|d| 0.64 * a[d] + 0.43 * b[d] + rng.sample());
        let norm = point.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in &mut point {
            *x /= norm;
        }
        (state, point)
    })
}
fn points(seed: u64, count: usize) -> Vec<Point> {
    point_stream(seed)
        .take(count)
        .map(|(_, point)| point)
        .collect()
}

fn p95(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[(times.len() * 95).div_ceil(100) - 1]
}

// Euclidean distance on unit vectors induces cosine order. Use the same
// distance function for the linear baseline and graph to isolate graph loss.
struct Angular;
impl Metric<Point> for Angular {
    type Unit = u64;
    fn distance(&self, a: &Point, b: &Point) -> u64 {
        let mut acc = [0f64; 8];
        for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
            for j in 0..8 {
                let d = f64::from(x[j]) - f64::from(y[j]);
                acc[j] += d * d;
            }
        }
        acc.iter().sum::<f64>().sqrt().to_bits()
    }
}
fn exact(points: &[Point], q: &Point) -> [usize; K] {
    let mut top = [(u64::MAX, usize::MAX); K];
    for (i, p) in points.iter().enumerate() {
        let pair = (Angular.distance(p, q), i);
        if pair < top[K - 1] {
            let at = top.partition_point(|entry| *entry < pair);
            top[at..].rotate_right(1);
            top[at] = pair;
        }
    }
    top.map(|(_, i)| i)
}

#[test]
#[ignore = "opt-in 384d HNSW quality and latency benchmark"]
fn hnsw_comparison() {
    let corpus = points(0x31415926, N);
    let queries = points(0x12345678, 105);
    let mut graph = Hnsw::<Angular, Point, Pcg64, 16, 32>::new_params(
        Angular,
        Params::new().ef_construction(160),
    );
    let mut searcher = Searcher::new();
    let start = Instant::now();
    for (i, p) in corpus.iter().enumerate() {
        assert_eq!(graph.insert(*p, &mut searcher), i);
    }
    eprintln!("HNSW build {:?}", start.elapsed());
    let mut times = Vec::new();
    let truth: Vec<_> = queries
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let start = Instant::now();
            let top = exact(&corpus, q);
            if i >= 5 {
                times.push(start.elapsed());
            }
            top
        })
        .collect();
    eprintln!("flat n={N} p95 {:?}", p95(times));
    for ef in [32, 128, 512] {
        let mut hits = 0;
        let mut times = Vec::new();
        let mut buffer = [Neighbor {
            index: 0,
            distance: 0,
        }; K];
        for (i, q) in queries.iter().enumerate() {
            let start = Instant::now();
            let nearest = graph.nearest(q, ef, &mut searcher, &mut buffer);
            if i >= 5 {
                times.push(start.elapsed());
                hits += nearest
                    .iter()
                    .filter(|n| truth[i].contains(&n.index))
                    .count();
            }
        }
        let recall = hits as f64 / (times.len() * K) as f64;
        eprintln!("HNSW ef={ef} recall@10={recall:.3} p95 {:?}", p95(times));
    }
}

async fn seed(conn: &mut SqliteConnection, corpus: &[Point]) -> Result<()> {
    sqlx::query("UPDATE embedding_config SET enabled=1")
        .execute(&mut *conn)
        .await?;
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i+1<?)
        INSERT INTO memories SELECT printf('m%06d',i),'title','','text','note',NULL,'[]','[]','normal','active',1,'','','','',0 FROM n")
        .bind(corpus.len() as i64).execute(&mut *conn).await?;
    sqlx::query(
        "INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
        SELECT id,1,0,title,'','','','' FROM memories ORDER BY id",
    )
    .execute(&mut *conn)
    .await?;
    for (batch, chunk) in corpus.chunks(256).enumerate() {
        let mut sql =
            Sql::new("INSERT INTO embedding_vectors(section_id,revision,model,generation,vector) ");
        sql.push_values(chunk.iter().enumerate(), |mut row, (i, p)| {
            row.push_bind((batch * 256 + i + 1) as i64)
                .push("1")
                .push_bind(MODEL)
                .push("1")
                .push_bind(p.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>());
        });
        sql.build().execute(&mut *conn).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "opt-in SQLx semantic scan benchmark"]
async fn sql_scan() -> Result<()> {
    let _serial = vectors::TEST_SLOT.lock().await;
    for n in [N, 10 * N] {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await?;
        sqlx::raw_sql(include_str!("../../../../migrations/0001_core.sql"))
            .execute(&pool)
            .await?;
        crate::init(&pool).await?;
        let corpus = points(0x31415926, n);
        let mut tx = pool.begin().await?;
        seed(&mut tx, &corpus).await?;
        tx.commit().await?;
        let queries = points(0x12345678, 23);
        let r =
            SearchRequest::deserialize(&json!({"query":"benchmark","limit":10,"semantic":true}))?;
        let mut times = Vec::new();
        let mut hot = Vec::new();
        let mut conn = pool.acquire().await?;
        for (i, q) in queries.iter().enumerate() {
            let mut candidates = Candidates::new();
            let vector = QueryVector {
                generation: 1,
                values: q.to_vec(),
            };
            let start = Instant::now();
            assert!(vectors::baseline(&mut conn, &r, &mut candidates, vector).await?);
            let elapsed = start.elapsed();
            if i >= 3 {
                times.push(elapsed);
            }
            let top = ranked(&candidates)
                .into_iter()
                .take(K)
                .map(|c| c.section as usize - 1)
                .collect::<Vec<_>>();
            assert_eq!(top, exact(&corpus, q));
            let mut cached = Candidates::new();
            let query = QueryVector {
                generation: 1,
                values: q.to_vec(),
            };
            let start = Instant::now();
            assert!(
                vectors::bounded(&mut conn, &r, &mut cached, query, vectors::admit().unwrap())
                    .await
            );
            let elapsed = start.elapsed();
            if i == 0 {
                eprintln!("cold cache n={n} {elapsed:?}");
            }
            if i >= 3 {
                hot.push(elapsed);
            }
            assert_eq!(
                ranked(&cached)
                    .iter()
                    .map(|c| (&c.id, c.score))
                    .collect::<Vec<_>>(),
                ranked(&candidates)
                    .iter()
                    .map(|c| (&c.id, c.score))
                    .collect::<Vec<_>>()
            );
        }
        eprintln!(
            "SQL stream n={n} p95 {:?}, hot cache p95 {:?}",
            p95(times),
            p95(hot)
        );
    }
    Ok(())
}

const WARM_REQUESTS: usize = 100;

// Each process uses the same fill query and 100 fixed, distinct warm queries.
// Reusing the fill query keeps retry counts from shifting the warm workload.
async fn controlled_run(
    db: &SqlitePool,
    r: &SearchRequest,
    queries: &[Point],
    truth: &[[(u64, usize); K]],
) -> Result<()> {
    let mut fill = Duration::ZERO;
    let mut fill_fallbacks = 0usize;
    let mut filled = false;
    let mut warm_attempts = Vec::new();
    let mut warm_hits = Vec::new();
    let mut warm_fallbacks = 0usize;
    let mut matches = 0usize;
    while warm_attempts.len() < WARM_REQUESTS {
        let index = if filled { 1 + warm_attempts.len() } else { 0 };
        let vector = QueryVector {
            generation: 1,
            values: queries[index].to_vec(),
        };
        let mut tx = db.begin().await?;
        let mut hits = Candidates::new();
        let start = Instant::now();
        let ok = if let Some(permit) = vectors::admit() {
            vectors::bounded(&mut tx, r, &mut hits, vector, permit).await
        } else {
            false
        };
        let elapsed = start.elapsed();
        tx.commit().await?;
        if filled {
            warm_attempts.push(elapsed);
            if ok {
                warm_hits.push(elapsed);
            } else {
                warm_fallbacks += 1;
            }
        } else {
            fill += elapsed;
            if !ok {
                fill_fallbacks += 1;
                ensure!(
                    fill_fallbacks < 64,
                    "fill failed after {fill_fallbacks} fallbacks in {fill:?}"
                );
            }
        }
        if !ok {
            assert!(hits.is_empty());
            continue;
        }
        let top = ranked(&hits)
            .iter()
            .take(K)
            .map(|c| c.section as usize - 1)
            .collect::<Vec<_>>();
        let agrees = top == truth[index].map(|(_, i)| i);
        if !filled {
            ensure!(agrees, "fill query disagrees with exhaustive ranking");
            filled = true;
        } else if agrees {
            matches += 1;
        }
    }
    let completed = warm_hits.len();
    let all_fallbacks = fill_fallbacks + warm_fallbacks;
    let requests = 1 + fill_fallbacks + warm_attempts.len();
    eprintln!(
        "fill={fill:?} fill_agreement=1/1 fill_fallbacks={fill_fallbacks}/{}",
        fill_fallbacks + 1
    );
    eprintln!(
        "warm_requests={WARM_REQUESTS} warm_attempt_p95={:?} warm_success_p95={:?} warm_agreement={matches}/{completed} warm_fallbacks={warm_fallbacks}/{WARM_REQUESTS} total_fallbacks={all_fallbacks}/{requests}",
        p95(warm_attempts),
        (!warm_hits.is_empty()).then(|| p95(warm_hits))
    );
    ensure!(completed > 20, "insufficient successful warm requests");
    ensure!(matches == completed, "warm ranking disagreement");
    Ok(())
}

// File-backed, two sections per memory. Seed in batches so process RSS
// includes only one copy of the vectors once the cache has been filled.
#[tokio::test]
#[ignore = "opt-in 100k or 200k section memory and fallback benchmark"]
async fn large_cache() -> Result<()> {
    let _serial = vectors::TEST_SLOT.lock().await;
    let n = std::env::var("ANKI_BENCH_VECTORS")
        .unwrap_or_else(|_| "200000".into())
        .parse::<usize>()?;
    assert!(matches!(n, 100000 | 200000));
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(dir.path().join("bench.sqlite"))
                .create_if_missing(true),
        )
        .await?;
    sqlx::raw_sql(include_str!("../../../../migrations/0001_core.sql"))
        .execute(&db)
        .await?;
    crate::init(&db).await?;
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE embedding_config SET enabled=1")
        .execute(&mut *tx)
        .await?;
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i+1<?)
        INSERT INTO memories SELECT printf('mem_00000000-0000-0000-0000-%012d',i),'title','','text','note',NULL,'[]','[]','normal','active',1,'','','','',0 FROM n")
        .bind((n/2) as i64).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
        SELECT id,1,ordinal,title,'','','','text' FROM memories CROSS JOIN (SELECT 0 AS ordinal UNION ALL SELECT 1) ORDER BY id,ordinal")
        .execute(&mut *tx).await?;
    let controlled = match std::env::var("ANKI_BENCH_WARM") {
        Ok(value) => {
            ensure!(value == "100", "set ANKI_BENCH_WARM=100 or leave it unset");
            true
        }
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => return Err(e.into()),
    };
    let queries = points(0x12345678, if controlled { 1 + WARM_REQUESTS } else { 23 });
    let mut truth = vec![[(u64::MAX, usize::MAX); K]; queries.len()];
    let mut corpus = point_stream(0x31415926);
    let mut starts = std::collections::HashSet::with_capacity(n);
    for start in (0..n).step_by(256) {
        let batch = corpus
            .by_ref()
            .take((n - start).min(256))
            .map(|(state, point)| {
                assert!(starts.insert(state), "duplicate vector starting state");
                point
            })
            .collect::<Vec<_>>();
        // Build independent exhaustive top-10 judgments for distinct memories.
        for (q, top) in queries.iter().zip(&mut truth) {
            for (i, pair) in batch.chunks_exact(2).enumerate() {
                let a = Angular.distance(q, &pair[0]);
                let b = Angular.distance(q, &pair[1]);
                let candidate = (a.min(b), start + 2 * i + usize::from(b < a));
                if candidate < top[K - 1] {
                    let at = top.partition_point(|entry| *entry < candidate);
                    top[at..].rotate_right(1);
                    top[at] = candidate;
                }
            }
        }
        let mut sql =
            Sql::new("INSERT INTO embedding_vectors(section_id,revision,model,generation,vector) ");
        sql.push_values(batch.iter().enumerate(), |mut row, (i, p)| {
            row.push_bind((start + i + 1) as i64)
                .push("1")
                .push_bind(MODEL)
                .push("1")
                .push_bind(p.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>());
        });
        sql.build().execute(&mut *tx).await?;
    }
    tx.commit().await?;
    assert_eq!(starts.len(), n);
    eprintln!(
        "seeded {n} sections, {} distinct starting states",
        starts.len()
    );
    drop(starts);
    let r = SearchRequest::deserialize(&json!({"query":"benchmark","limit":10,"semantic":true}))?;
    if controlled {
        let result = controlled_run(&db, &r, &queries, &truth).await;
        db.close().await;
        return result;
    }
    let mut hot = Vec::new();
    let mut failures = 0;
    let mut cold = None;
    let mut first = None;
    let mut cumulative = Duration::ZERO;
    for (i, q) in queries.iter().enumerate() {
        let mut tx = db.begin().await?;
        let mut hits = Candidates::new();
        let vector = QueryVector {
            generation: 1,
            values: q.to_vec(),
        };
        let start = Instant::now();
        let ok = if let Some(permit) = vectors::admit() {
            vectors::bounded(&mut tx, &r, &mut hits, vector, permit).await
        } else {
            false
        };
        let elapsed = start.elapsed();
        tx.commit().await?;
        first.get_or_insert(elapsed);
        if cold.is_none() {
            cumulative += elapsed;
        }
        if !ok {
            failures += 1;
            assert!(hits.is_empty());
            continue;
        }
        if cold.is_none() {
            cold = Some(elapsed);
        } else if i >= 3 {
            hot.push(elapsed);
        }
        let top = ranked(&hits)
            .iter()
            .take(K)
            .map(|c| c.section as usize - 1)
            .collect::<Vec<_>>();
        assert_eq!(top, truth[i].map(|(_, i)| i));
    }
    eprintln!(
        "n={n} first={first:?} first_success={cold:?} cumulative_fill={cumulative:?} hot_samples={} hot_p95={:?} fallback={failures}/{}",
        hot.len(),
        (!hot.is_empty()).then(|| p95(hot)),
        queries.len()
    );
    eprintln!(
        "exact top-ten agreement {}/{} completed queries",
        queries.len() - failures,
        queries.len() - failures
    );
    db.close().await;
    ensure!(failures < queries.len(), "no completed semantic queries");
    Ok(())
}
