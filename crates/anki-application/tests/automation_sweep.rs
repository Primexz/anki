//! Reproducible, disposable stress fixture. Run with --ignored --nocapture.
use anki_application::Service;
use serde_json::json;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn p99(times: &mut [Duration]) -> Duration {
    times.sort_unstable();
    times[times.len() * 99 / 100]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "100k-row maintenance sweep with concurrent traffic"]
async fn large_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let service = Service::open(dir.path().join("bench.db")).await.unwrap();
    let id = service
        .execute(
            "owner",
            "memories.create",
            json!({
                "title":"Traffic", "content":"Original", "project_id":null,
                "idempotency_key":Uuid::now_v7().to_string()
            }),
        )
        .await
        .unwrap()["id"]
        .clone();
    // Stress one very common review title and one scope. The synthetic rows
    // need only the core and review indexes. Exercise full canonical reads and
    // writes against the independent real memory throughout the sweep.
    sqlx::raw_sql(
        r#"
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
            importance,status,revision,created_at,created_by,updated_at,updated_by,
            content_fingerprint,review_title,review_terms)
        SELECT printf('m%08d',i),'Guide','','Item '||i,'preference',NULL,'[]','[]',
            'normal','active',1,datetime('now'),'owner',datetime('now'),'owner',
            randomblob(32),'guide',zeroblob(8) FROM n;
        INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
        SELECT id,revision,0,title,'','','','' FROM memories WHERE id GLOB 'm[0-9]*';
        DELETE FROM maintenance_dirty;
    "#,
    )
    .execute(service.pool())
    .await
    .unwrap();
    let mut pages = Vec::new();
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    // Run back-to-back pages, omitting the worker's ~1s inter-page delay.
    // Always start the tick first so a concurrent write contends for its lock.
    // Sample at least 100 concurrent calls for the p99. Set FULL_SWEEP=1
    // to also verify the full pass and the number of page boundaries.
    let full = std::env::var_os("FULL_SWEEP").is_some();
    for rev in 1..=if full { 1600 } else { 128 } {
        let start = Instant::now();
        let (more, (), ()) = tokio::join!(biased;
            async {
                let more = service.maintenance_tick_with(15,24,7).await.unwrap();
                pages.push(start.elapsed());
                more
            },
            async {
                let start = Instant::now();
                service.execute("owner","memories.get",json!({"id":id})).await.unwrap();
                reads.push(start.elapsed());
            },
            async {
                let start = Instant::now();
                service.execute("owner","memories.update",json!({"id":id,
                    "content":format!("Traffic {rev}"),"expected_revision":rev})).await.unwrap();
                writes.push(start.elapsed());
            }
        );
        if !more {
            break;
        }
    }
    assert_eq!(pages.len(), if full { 1563 } else { 128 });
    let elapsed = pages.iter().sum::<Duration>();
    eprintln!(
        "{} pages, total {:?}, mean {:?}, p99 tick {:?}, read {:?}, write {:?}",
        pages.len(),
        elapsed,
        elapsed / pages.len() as u32,
        p99(&mut pages),
        p99(&mut reads),
        p99(&mut writes)
    );
}
