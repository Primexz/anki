//! One non-queueing permit covers inference, the database scan and any
//! blocking CPU work. Overload and deadline expiry leave lexical hits intact.
use super::*;
use anki_embeddings::{DIM, QueryVector};
use futures_util::TryStreamExt;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, MutexGuard};

const DEADLINE: Duration = Duration::from_secs(2);
// Single process-wide snapshot. Fixed vector dimensions and bounded IDs
// keep payload under 384 MiB, including spare Vec capacity.
const MAX_ROWS: usize = 200_000;
const MAX_ID: usize = 128;
type Best = Vec<(f64, String, i64)>;
struct Record {
    id: Box<str>,
    section: i64,
    values: Box<[f32; DIM]>,
    norm2: f64,
}
const _: () =
    assert!(MAX_ROWS * (MAX_ID + DIM * 4 + 2 * std::mem::size_of::<Record>()) <= 384 * 1024 * 1024);

fn norm2(values: &[f32]) -> f64 {
    values.iter().map(|&x| f64::from(x) * f64::from(x)).sum()
}
impl Record {
    // Match the stream's f64 accumulation and normalization order. Decode
    // little-endian bytes and calculate document norms once per snapshot.
    fn score(&self, q: &[f32], query_norm2: f64) -> f64 {
        let dot: f64 = q
            .iter()
            .zip(self.values.iter())
            .map(|(&x, &y)| f64::from(x) * f64::from(y))
            .sum();
        (dot / (query_norm2 * self.norm2).sqrt()).clamp(-1., 1.)
    }
}

#[derive(PartialEq)]
struct Key {
    epoch: Vec<u8>,
    generation: i64,
    project: Option<String>,
    all: bool,
    kind: Option<String>,
    startup: bool,
}
impl Key {
    async fn read(
        conn: &mut SqliteConnection,
        r: &SearchRequest,
        generation: i64,
    ) -> Result<Option<Self>> {
        // Mutable normalized reference/tag tables stay on the scoped SQL path.
        if r.has_source() || r.tag.is_some() {
            return Ok(None);
        }
        let token: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT token FROM search_vector_epoch,embedding_config
            WHERE enabled=1 AND generation=? AND model=?",
        )
        .bind(generation)
        .bind(anki_embeddings::MODEL)
        .fetch_optional(conn)
        .await?;
        Ok(token.map(|epoch| Self {
            epoch,
            generation,
            project: r.project.clone(),
            all: r.all_projects == Some(true),
            kind: r.kind.clone(),
            startup: r.startup == Some(true),
        }))
    }
}
pub(super) struct Snapshot {
    key: Key,
    records: Vec<Record>,
    last_section: i64,
    complete: bool,
}
pub(super) type Permit = MutexGuard<'static, Option<Snapshot>>;
static SLOT: Mutex<Option<Snapshot>> = Mutex::const_new(None);

#[cfg(test)]
pub(super) static TEST_SLOT: Mutex<()> = Mutex::const_new(());

/// Serialize eviction with scans, including a detached blocking scorer.
/// Drop both partial and complete snapshots before changing database state.
/// Holding the guard through the operation prevents a concurrent refill.
pub async fn embeddings(pool: &SqlitePool, home: &std::path::Path, action: &str) -> Result<Value> {
    if matches!(action, "disable" | "remove") {
        let mut slot = SLOT.lock().await;
        *slot = None;
        return anki_embeddings::embeddings(pool, home, action).await;
    }
    anki_embeddings::embeddings(pool, home, action).await
}

pub(super) fn admit() -> Option<Permit> {
    SLOT.try_lock().ok()
}

pub(super) async fn bounded(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    results: &mut Candidates,
    vector: QueryVector,
    permit: Permit,
) -> bool {
    let scan = cached(conn, r, vector, permit, MAX_ROWS);
    match tokio::time::timeout(DEADLINE, scan).await {
        Ok(Ok(best)) => merge_best(results, best),
        _ => false,
    }
}

async fn cached(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    vector: QueryVector,
    mut permit: Permit,
    row_limit: usize,
) -> Result<Best> {
    let deadline = Instant::now() + DEADLINE;
    let Some(key) = Key::read(conn, r, vector.generation).await? else {
        return stream(conn, r, vector).await;
    };
    if permit.as_ref().is_none_or(|s| s.key != key) {
        if oversized(conn, r, vector.generation, row_limit as i64).await? {
            return stream(conn, r, vector).await;
        }
        *permit = Some(Snapshot {
            key,
            records: Vec::new(),
            last_section: 0,
            complete: false,
        });
    }
    // A timeout can leave a partial fill in the slot. Only continue from it
    // after reading the same epoch and scope in the next transaction.
    let snapshot = permit.as_mut().unwrap();
    if !snapshot.complete {
        fill(conn, r, snapshot).await?;
    }
    let cap = r.pool() as usize;
    // Keep the permit until the blocking task actually stops, even if
    // the HTTP request is cancelled while waiting on this join handle.
    tokio::task::spawn_blocking(move || {
        let mut best = Best::new();
        let query_norm2 = norm2(&vector.values);
        ensure!(
            vector.values.len() == DIM && query_norm2 > 0. && query_norm2.is_finite(),
            "invalid query vector"
        );
        for batch in permit.as_ref().unwrap().records.chunks(256) {
            ensure!(Instant::now() < deadline, "semantic scan timed out");
            for row in batch {
                let score = row.score(&vector.values, query_norm2);
                consider(&mut best, cap, score, &row.id, row.section);
            }
        }
        Ok(best)
    })
    .await?
}

// The cursor and records advance synchronously between await points. No
// ranking is emitted from this pass, even when a caller cancels mid-stream.
async fn fill(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    snapshot: &mut Snapshot,
) -> Result<()> {
    let mut sql = vector_rows(r, snapshot.key.generation, false);
    sql.push(" AND v.section_id>")
        .push_bind(snapshot.last_section)
        .push(" ORDER BY v.section_id");
    let mut stream = sql.build().fetch(conn);
    let mut count = 0usize;
    while let Some(row) = stream.try_next().await? {
        count += 1;
        if count.is_multiple_of(256) {
            tokio::task::yield_now().await;
        }
        let section: i64 = row.try_get("section_id")?;
        let id: &str = row.try_get("id")?;
        let bytes: &[u8] = row.try_get("vector")?;
        ensure!(
            id.len() <= MAX_ID && snapshot.records.len() < MAX_ROWS,
            "invalid cached vector record"
        );
        if bytes.len() == 4 * DIM {
            let values = Box::new(std::array::from_fn(|i| {
                f32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
            }));
            let squared = norm2(values.as_slice());
            if squared > 0. && squared.is_finite() {
                snapshot.records.push(Record {
                    id: id.into(),
                    section,
                    norm2: squared,
                    values,
                });
            }
        }
        snapshot.last_section = section;
    }
    snapshot.complete = true;
    Ok(())
}

#[cfg(test)]
pub(super) async fn baseline(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    results: &mut Candidates,
    vector: QueryVector,
) -> Result<bool> {
    Ok(merge_best(results, stream(conn, r, vector).await?))
}

fn vector_rows(r: &SearchRequest, generation: i64, probe: bool) -> Sql {
    let mut sql = Sql::new(if probe {
        "SELECT 1"
    } else {
        "SELECT m.id,s.section_id,v.vector"
    });
    sql.push(
        " FROM embedding_vectors v
        JOIN embedding_config c ON c.enabled=1 AND c.model=v.model AND c.generation=v.generation
        JOIN search_sections s ON s.section_id=v.section_id AND s.revision=v.revision
        JOIN memories m ON m.id=s.memory_id WHERE v.model=",
    );
    sql.push_bind(anki_embeddings::MODEL)
        .push(" AND v.generation=")
        .push_bind(generation);
    scope(&mut sql, r);
    sql
}

// Avoid filling then discarding hundreds of MiB on every oversized search.
// Only count scoped rows if the generation itself could exceed the cap.
async fn oversized(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    generation: i64,
    cap: i64,
) -> Result<bool> {
    let large: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM embedding_vectors
        INDEXED BY search_vector_generation WHERE generation=? LIMIT 1 OFFSET ?)",
    )
    .bind(generation)
    .bind(cap)
    .fetch_one(&mut *conn)
    .await?;
    if !large {
        return Ok(false);
    }
    let mut sql = vector_rows(r, generation, true);
    sql.push(" LIMIT 1 OFFSET ").push_bind(cap);
    Ok(sql.build().fetch_optional(conn).await?.is_some())
}

async fn stream(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    vector: QueryVector,
) -> Result<Best> {
    let mut sql = vector_rows(r, vector.generation, false);
    let mut stream = sql.build().fetch(conn);

    let mut best = Best::new();
    let mut count = 0usize;
    while let Some(row) = stream.try_next().await? {
        count += 1;
        if count.is_multiple_of(256) {
            tokio::task::yield_now().await;
        }
        let bytes: &[u8] = row.try_get("vector")?;
        let Some(score) = anki_embeddings::cosine(&vector.values, bytes) else {
            continue;
        };
        let id: &str = row.try_get("id")?;
        let section: i64 = row.try_get("section_id")?;
        consider(&mut best, r.pool() as usize, score, id, section);
    }
    Ok(best)
}

fn consider(best: &mut Best, cap: usize, score: f64, id: &str, section: i64) {
    let pos = best.partition_point(|(s, k, n)| {
        *s > score || (*s == score && (k.as_str(), *n) < (id, section))
    });
    if pos >= cap {
        return;
    }
    if let Some(old) = best.iter().position(|(_, k, _)| k == id) {
        if old < pos {
            return;
        }
        best.remove(old);
    }
    best.insert(pos, (score, id.to_owned(), section));
    best.truncate(cap);
}
fn merge_best(results: &mut Candidates, best: Best) -> bool {
    let available = !best.is_empty();
    for (i, (similarity, id, section)) in best.into_iter().enumerate() {
        let c = Candidate::get_or_insert(results, id, section);
        c.signals.cosine = Some(c.contribute(i + 1, 1., similarity));
    }
    available
}

#[cfg(test)]
mod tests {
    use super::*;
    use anki_embeddings::MODEL;

    async fn lookup(db: &SqlitePool, input: Value) -> Result<Vec<String>> {
        let r = SearchRequest::deserialize(&input)?;
        let mut tx = db.begin().await?;
        let mut results = Candidates::new();
        let vector = QueryVector {
            generation: 1,
            values: vec![1.; DIM],
        };
        bounded(&mut tx, &r, &mut results, vector, admit().unwrap()).await;
        tx.commit().await?;
        Ok(results.into_keys().collect())
    }

    #[test]
    fn precomputed_score_matches_stream_bits() {
        let q: [f32; DIM] = std::array::from_fn(|i| (i as f32 - 71.) / 37.);
        let values: Box<[f32; DIM]> =
            Box::new(std::array::from_fn(|i| ((i * 503) % 117) as f32 - 52.));
        let bytes = values
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect::<Vec<_>>();
        let row = Record {
            id: "x".into(),
            section: 1,
            norm2: norm2(values.as_slice()),
            values,
        };
        assert_eq!(
            row.score(&q, norm2(&q)).to_bits(),
            anki_embeddings::cosine(&q, &bytes).unwrap().to_bits()
        );
    }

    fn interrupt_after_one() {
        let mut slot = admit().unwrap();
        let snapshot = slot.as_mut().unwrap();
        assert_eq!(snapshot.records.len(), 2);
        snapshot.records.truncate(1);
        snapshot.last_section = snapshot.records[0].section;
        snapshot.complete = false;
    }

    #[tokio::test]
    async fn capacity_boundary_and_admin_eviction() -> Result<()> {
        let _serial = TEST_SLOT.lock().await;
        *SLOT.lock().await = None;
        let home = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await?;
        sqlx::raw_sql(include_str!("../../../../migrations/0001_core.sql"))
            .execute(&pool)
            .await?;
        crate::init(&pool).await?;
        sqlx::raw_sql("INSERT INTO memories VALUES('a','first','','body','note',NULL,'[]','[]','normal','active',1,'','','','',0),
              ('b','second','','body','note',NULL,'[]','[]','normal','active',1,'','','','',0);
            INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
              SELECT id,1,0,title,'','','','' FROM memories;").execute(&pool).await?;
        let r = SearchRequest::deserialize(&json!({}))?;
        for action in ["disable", "remove"] {
            let generation: i64 =
                sqlx::query_scalar("UPDATE embedding_config SET enabled=1 RETURNING generation")
                    .fetch_one(&pool)
                    .await?;
            sqlx::query("INSERT INTO embedding_vectors SELECT section_id,revision,?,?,? FROM search_sections")
                .bind(MODEL).bind(generation).bind(1f32.to_le_bytes().repeat(DIM)).execute(&pool).await?;
            let vector = || QueryVector {
                generation,
                values: vec![1.; DIM],
            };
            let mut tx = pool.begin().await?;
            let expected = stream(&mut tx, &r, vector()).await?;
            assert_eq!(expected.len(), 2);
            // Two rows exceed a one-row cap. Neither request should stage any records.
            for _ in 0..2 {
                assert_eq!(
                    cached(&mut tx, &r, vector(), admit().unwrap(), 1).await?,
                    expected
                );
                assert!(admit().unwrap().is_none());
            }
            // Exactly at capacity, retain both records.
            assert_eq!(
                cached(&mut tx, &r, vector(), admit().unwrap(), 2).await?,
                expected
            );
            tx.commit().await?;
            if action == "remove" {
                interrupt_after_one();
            }
            let busy = admit().unwrap();
            assert_eq!(
                busy.as_ref().unwrap().records.len(),
                if action == "disable" { 2 } else { 1 }
            );
            let admin = crate::embeddings(&pool, home.path(), action);
            tokio::pin!(admin);
            // Admin cannot return while a scorer or fill still owns the slot.
            assert!(futures_util::poll!(&mut admin).is_pending());
            drop(busy);
            let status = admin.await?;
            assert_eq!(status["enabled"], false);
            assert_eq!(status["vectors"], 0);
            assert!(admit().unwrap().is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_scope_invalidation_and_overload() -> Result<()> {
        let _serial = TEST_SLOT.lock().await;
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await?;
        sqlx::raw_sql(include_str!("../../../../migrations/0001_core.sql"))
            .execute(&db)
            .await?;
        crate::init(&db).await?;
        sqlx::raw_sql("INSERT INTO projects VALUES('p','project','','');
            UPDATE embedding_config SET enabled=1;
            INSERT INTO memories VALUES('a','match','','body','note',NULL,'[]','[]','normal','active',1,'','','','',0),
              ('b','private','','body','note','p','[]','[]','high','active',1,'','','','',0);
            INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
              SELECT id,1,0,title,'','','','' FROM memories;").execute(&db).await?;
        sqlx::query(
            "INSERT INTO embedding_vectors SELECT section_id,revision,?,1,? FROM search_sections",
        )
        .bind(MODEL)
        .bind(1f32.to_le_bytes().repeat(DIM))
        .execute(&db)
        .await?;
        let mut conn = db.acquire().await?;
        let shared = SearchRequest::deserialize(&json!({}))?;
        let all = SearchRequest::deserialize(&json!({"all_projects":true}))?;
        assert!(!oversized(&mut conn, &shared, 1, 1).await?);
        assert!(oversized(&mut conn, &all, 1, 1).await?);
        assert!(!oversized(&mut conn, &all, 1, 2).await?);
        drop(conn);
        for _ in 0..2 {
            assert_eq!(lookup(&db, json!({})).await?, ["a"]);
        }
        assert_eq!(lookup(&db, json!({"project":"p"})).await?, ["a", "b"]);
        assert_eq!(
            lookup(&db, json!({"project":"p","startup":true})).await?,
            ["b"]
        );
        assert!(
            lookup(&db, json!({"project":"p","kind":"fact"}))
                .await?
                .is_empty()
        );
        assert_eq!(lookup(&db, json!({"all_projects":true})).await?, ["a", "b"]);
        assert!(
            lookup(&db, json!({"all_projects":true,"tag":"absent"}))
                .await?
                .is_empty()
        );
        assert!(
            lookup(&db, json!({"all_projects":true,"file":"absent"}))
                .await?
                .is_empty()
        );
        // A cancelled fill resumes from its last section. A subsequent
        // change must discard even the portion already staged.
        interrupt_after_one();
        assert_eq!(lookup(&db, json!({"all_projects":true})).await?, ["a", "b"]);
        interrupt_after_one();
        sqlx::query("UPDATE memories SET status='archived' WHERE id='a'")
            .execute(&db)
            .await?;
        assert_eq!(lookup(&db, json!({"all_projects":true})).await?, ["b"]);
        sqlx::query("UPDATE memories SET status='active' WHERE id='a'")
            .execute(&db)
            .await?;
        sqlx::query("UPDATE memories SET status='archived' WHERE id='b'")
            .execute(&db)
            .await?;
        assert_eq!(lookup(&db, json!({"all_projects":true})).await?, ["a"]);
        sqlx::query("UPDATE memories SET revision=2 WHERE id='a'")
            .execute(&db)
            .await?;
        assert!(lookup(&db, json!({"all_projects":true})).await?.is_empty());
        sqlx::query("UPDATE memories SET revision=1 WHERE id='a'")
            .execute(&db)
            .await?;
        assert_eq!(lookup(&db, json!({})).await?, ["a"]);
        crate::reindex(&db).await?;
        assert!(lookup(&db, json!({})).await?.is_empty());

        // Simulate an in-flight semantic request. All callers must still
        // complete through lexical retrieval, even with one SQLite connection.
        let _busy = admit().unwrap();
        assert!(admit().is_none());
        let mut tasks = tokio::task::JoinSet::new();
        for semantic in [true, true, true, true, true, true, false] {
            let pool = db.clone();
            tasks.spawn(async move {
                let out = search(
                    &pool,
                    &json!({"query":"match","semantic":semantic,"explain":true}),
                )
                .await
                .unwrap();
                assert_eq!(out["results"][0]["id"], "a");
                assert_eq!(
                    out["results"][0]["explanation"]["semantic"],
                    if semantic { "unavailable" } else { "off" }
                );
            });
        }
        tokio::time::timeout(DEADLINE, async {
            while let Some(task) = tasks.join_next().await {
                task.unwrap();
            }
        })
        .await?;
        Ok(())
    }
}
