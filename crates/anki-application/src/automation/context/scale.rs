//! cargo test --release --locked -p anki-application --lib automation::context::scale -- --ignored --nocapture
use super::*;
use crate::Service;
use std::time::{Duration, Instant};

// Unique titles and fingerprints. The only common signal is a pair of
// distinctive terms in the body. Keep section IDs in canonical write order.
async fn seed(pool: &SqlitePool, n: usize) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(r#"
        WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i+1<?)
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
            importance,status,revision,created_at,created_by,updated_at,updated_by,
            content_fingerprint,review_title,review_terms)
        SELECT printf('mem_%08d',i),printf('task%08d',i),'',printf('quartzite observability %08d',i),
            'fact','p','[]','[]','normal','active',1,'2020-01-01T00:00:00Z','owner',
            '2020-01-01T00:00:00Z','owner',unhex(printf('%064x',i)),printf('task%08d',i),zeroblob(8)
        FROM n"#).bind(n as i64).execute(&mut *tx).await?;
    sqlx::raw_sql(
        r#"
        INSERT INTO memory_revisions
            SELECT id,revision,json_object('id',id,'revision',revision,'title',title,
                'summary',summary,'content',content,'kind',kind,'project_id',project_id,
                'tags',json(tags),'references',json("references"),'importance',importance,
                'status',status,'created_at',created_at,'created_by',created_by,
                'updated_at',updated_at,'updated_by',updated_by) FROM memories;
        INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
            SELECT id,1,v,CASE WHEN v=0 THEN title ELSE '' END,'','','',
                CASE WHEN v=1 THEN content ELSE '' END
            FROM memories CROSS JOIN (SELECT 0 AS v UNION ALL SELECT 1) ORDER BY id,v;
        INSERT INTO search_identifiers SELECT title,section_id FROM search_sections WHERE ordinal=0;
        UPDATE background_jobs SET fresh=0,due_at=0,pending_at=0;
    "#,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn pending(service: &Service) -> Result<usize> {
    Ok(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM background_jobs WHERE due_at IS NOT NULL",
        )
        .fetch_one(service.pool())
        .await? as usize,
    )
}

async fn progress(n: usize, budget: usize) -> Result<Vec<usize>> {
    let (_dir, service) = tests::fixture().await?;
    seed(service.pool(), n).await?;
    let mut left = n;
    let mut groups = Vec::new();
    while left > 0 {
        let review = service
            .maintenance_next(budget)
            .await?
            .expect("pending anchor");
        let count = review["memories"].as_array().unwrap().len();
        service
            .maintenance_finish(
                review["review_id"].as_str().unwrap(),
                json!({"actions":[{"action":"skip","reason":"Synthetic fixture"}]}),
            )
            .await?;
        let next = pending(&service).await?;
        // Only the final group may use spare space for completed evidence.
        assert_eq!(left - next, count.min(left));
        assert!(left - next >= groups.first().copied().unwrap_or(2).min(left));
        groups.push(left - next);
        left = next;
    }
    Ok(groups)
}

#[tokio::test]
async fn successive_groups_advance_past_completed_postings() -> Result<()> {
    let groups = progress(800, 10_000).await?;
    assert!(groups.len() >= 4);
    Ok(())
}

#[tokio::test]
async fn wrapped_postings_prefer_pending_and_preserve_dense_edges() -> Result<()> {
    let (_dir, service) = tests::fixture().await?;
    let pool = service.pool();
    seed(pool, 101).await?;
    // The highest ID must wrap past already-complete hits to find a
    // pending body match which is unrelated to the anchor by any edge.
    sqlx::query(
        "UPDATE background_jobs SET due_at=NULL,pending_at=NULL,reviewed_at=unixepoch()
        WHERE memory_id NOT IN ('mem_00000100','mem_00000087')",
    )
    .execute(pool)
    .await?;
    let review = assemble(pool, "mem_00000100", 260, &HashSet::new(), &[])
        .await?
        .unwrap();
    assert_eq!(review["memories"][1]["id"], "mem_00000087");
    // Make the last selected vertex a hub whose adjacency exceeds the
    // sparse probe size. Verify both directions, including edges >64.
    sqlx::raw_sql("INSERT INTO relations SELECT id,'mem_00000099','references' FROM memories WHERE id<'mem_00000099';
        INSERT INTO relations VALUES('mem_00000099','mem_00000002','depends_on');
        UPDATE background_jobs SET due_at=0,pending_at=0;").execute(pool).await?;
    let review = assemble(pool, "mem_00000100", 30_000, &HashSet::new(), &[])
        .await?
        .unwrap();
    assert_eq!(review["memories"].as_array().unwrap().len(), 101);
    assert_eq!(review["relations"].as_array().unwrap().len(), 100);
    Ok(())
}

async fn timed_search(service: &Service) -> Result<Duration> {
    let start = Instant::now();
    let hits = service
        .execute(
            "owner",
            "search",
            json!({"query":"task00000010","project":"p"}),
        )
        .await?;
    assert_eq!(hits["results"][0]["id"], "mem_00000010");
    Ok(start.elapsed())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "10k shared terms and sparse connected assembly"]
async fn shared_terms_and_chains() -> Result<()> {
    let groups = progress(10_000, 110_000).await?;
    eprintln!(
        "10k shared terms, 110k input tokens: {} requests, pending reductions {groups:?}",
        groups.len()
    );
    for n in [100, 1000, 5000] {
        let (_dir, service) = tests::fixture().await?;
        let pool = service.pool();
        seed(pool, n).await?;
        for linked in [false, true] {
            if linked {
                sqlx::raw_sql(
                    "INSERT INTO relations SELECT a.id,b.id,'depends_on' FROM memories a
                    JOIN memories b ON b.rowid=a.rowid+1;
                    UPDATE background_jobs SET due_at=0;",
                )
                .execute(pool)
                .await?;
            }
            let mut assembly = Vec::new();
            let mut concurrent = Vec::new();
            for _ in 0..10 {
                let (result, read) = tokio::join!(
                    async {
                        let start = Instant::now();
                        let review =
                            assemble(pool, "mem_00000000", 1_000_000, &HashSet::new(), &[]).await;
                        assembly.push(start.elapsed());
                        review
                    },
                    timed_search(&service)
                );
                concurrent.push(read?);
                let review = result?.unwrap();
                assert_eq!(review["memories"].as_array().unwrap().len(), n);
                assert_eq!(
                    review["relations"].as_array().unwrap().len(),
                    if linked { n - 1 } else { 0 }
                );
            }
            assembly.sort_unstable();
            concurrent.sort_unstable();
            eprintln!(
                "{n} notes linked={linked}, 10 samples: assembly p50={:?} max={:?}, search p50={:?} max={:?}",
                assembly[4], assembly[9], concurrent[4], concurrent[9]
            );
        }
    }
    Ok(())
}
