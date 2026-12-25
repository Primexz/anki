//! cargo test --release -p anki-application --test context_scale -- --ignored --nocapture
//! Disposable WAL database, deterministic fixtures, no provider or model.
use anki_application::Service;
use serde_json::json;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn seed(service: &Service, rows: i64, common: bool) -> Result<()> {
    // Each topic spans two projects. Include both immutable and projected
    // representations and deterministic equality keys without timing indexing.
    let mut tx = service.pool().begin().await?;
    sqlx::query("INSERT INTO projects VALUES('p','primary','',''),('q','other','','')")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"
        WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i+1<?),
        fixtures AS (SELECT i,printf('router%06d',i/64) AS topic FROM n)
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
            importance,status,revision,created_at,created_by,updated_at,updated_by,
            content_fingerprint,review_title,review_terms)
        SELECT printf('mem_%08d',i),topic,'',topic||' uses checksum '||i,'procedure',
            CASE WHEN i%2=0 THEN 'p' ELSE 'q' END,CASE WHEN ?2 THEN json_array(topic,'common') ELSE json_array(topic) END,
            json_array(json_object('path','src/'||topic||'.rs','symbol',topic)),
            'normal','active',1,'2020-01-01T00:00:00Z','owner','2020-01-01T00:00:00Z','owner',
            unhex(printf('%064x',i)),topic,zeroblob(8) FROM fixtures
    "#,
    )
    .bind(rows)
    .bind(common)
    .execute(&mut *tx)
    .await?;
    sqlx::raw_sql(
        r#"
        INSERT INTO memory_revisions
            SELECT id,revision,json_object('id',id,'revision',revision,'title',title,
                'summary',summary,'content',content,'kind',kind,'project_id',project_id,
                'tags',json(tags),'references',json("references"),'importance',importance,
                'status',status,'created_at',created_at,'created_by',created_by,
                'updated_at',updated_at,'updated_by',updated_by) FROM memories;
        INSERT INTO memory_tags SELECT m.id,t.value FROM memories m,json_each(m.tags) t;
        INSERT INTO memory_references(memory_id,ordinal,path,symbol)
            SELECT id,0,'src/'||title||'.rs',title FROM memories;
        INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
            SELECT id,1,0,title,'',title||CASE WHEN json_array_length(tags)=2 THEN ' common' ELSE '' END,'src/'||title||'.rs '||title,'' FROM memories;
        INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
            SELECT id,1,1,'','','','',content FROM memories;
        INSERT INTO search_identifiers SELECT title,section_id FROM search_sections WHERE ordinal=0;
        INSERT INTO relations
            SELECT a.id,b.id,'depends_on' FROM memories a JOIN memories b ON b.rowid=a.rowid+2
            WHERE (a.rowid-1)%64<62;
        UPDATE background_jobs SET fresh=0,due_at=0,pending_at=0;
    "#,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn search(service: &Service, topic: i64) -> Result<Duration> {
    let query = json!({"query":format!("router{topic:06}"),"project":"p","limit":5});
    let start = Instant::now();
    let hits = service.execute("owner", "search", query).await?;
    let elapsed = start.elapsed();
    assert_eq!(hits["results"].as_array().unwrap().len(), 5);
    Ok(elapsed)
}

async fn measure(rows: i64, samples: i64, common: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let service = Service::open(tmp.path().join("synthetic.db")).await?;
    seed(&service, rows, common).await?;
    // The tight budget leaves ~250 bytes after the anchor, enough to
    // trigger discovery but insufficient for another 309-byte record.
    let budget = if common { 256 } else { 110_000 };
    let scenario = if common {
        "common tag, no neighbor fits"
    } else {
        "topic clusters"
    };
    let mut baseline = Vec::new();
    let mut concurrent = Vec::new();
    let mut discovery = Vec::new();
    let topic = |i| (i * 7919) % (rows / 64);
    for i in 0..samples {
        baseline.push(search(&service, topic(i)).await?);
    }
    for i in 0..samples {
        let (review, elapsed) = tokio::join!(
            async {
                let start = Instant::now();
                let review = service.maintenance_next(budget).await;
                discovery.push(start.elapsed());
                review
            },
            search(&service, topic(i))
        );
        concurrent.push(elapsed?);
        let review = review?.expect("ready historical cluster");
        let memories = review["memories"].as_array().unwrap();
        assert_eq!(memories.len(), if common { 1 } else { 32 });
        assert_eq!(
            review["relations"].as_array().unwrap().len(),
            memories.len() - 1
        );
        let parity =
            |m: &serde_json::Value| m["id"].as_str().unwrap()[4..].parse::<i64>().unwrap() % 2;
        assert!(memories.iter().all(|m| parity(m) == parity(&memories[0])));
        service
            .maintenance_finish(
                review["review_id"].as_str().unwrap(),
                json!({"actions":[{"action":"skip","reason":"Synthetic benchmark"}]}),
            )
            .await?;
    }
    for (name, mut times) in [
        ("search", baseline),
        ("concurrent search", concurrent),
        ("discovery + lease", discovery),
    ] {
        times.sort_unstable();
        let percentile = |p: usize| times[(times.len() * p).div_ceil(100) - 1];
        eprintln!(
            "{rows} records, {scenario}, {samples} samples, {name}: p50={:?} p95={:?} p99={:?}",
            percentile(50),
            percentile(95),
            percentile(99)
        );
    }
    service.pool().close().await;
    Ok(())
}

#[tokio::test]
async fn fixture_smoke() -> Result<()> {
    measure(128, 2, false).await?;
    measure(128, 2, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "10k/100k maintenance discovery with concurrent recall"]
async fn discovery_with_search() -> Result<()> {
    for rows in [10_000, 100_000] {
        measure(rows, 100, false).await?;
        measure(rows, 100, true).await?;
    }
    Ok(())
}
