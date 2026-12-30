use anki_application::Service;
use serde_json::{Value, json};
use sqlx::{
    SqlSafeStr,
    migrate::{Migration, MigrationType, Migrator},
    sqlite::SqliteConnectOptions,
};
use uuid::Uuid;

async fn run(s: &Service, op: &str, input: Value) -> Value {
    s.execute("owner", op, input).await.unwrap()
}
async fn remember(
    s: &Service,
    title: &str,
    content: &str,
    file: Option<&str>,
    project: Option<&str>,
) -> String {
    let refs = file
        .map(|path| json!([{"path":path},{"path":path,"symbol":"another"}]))
        .unwrap_or(json!([]));
    let created = run(
        s,
        "memories.create",
        json!({"title":title,"content":content,"references":refs,
        "project_id":project,"idempotency_key":Uuid::now_v7().to_string()}),
    )
    .await;
    created["id"].as_str().unwrap().to_string()
}
async fn candidates(s: &Service, reason: &str) -> Vec<Value> {
    run(
        s,
        "maintenance.review",
        json!({"reason":reason,"all_projects":true}),
    )
    .await["candidates"]
        .as_array()
        .unwrap()
        .clone()
}
fn contains(rows: &[Value], a: &str, b: &str) -> bool {
    rows.iter()
        .any(|e| e["id"] == a && e["other_id"] == b || e["id"] == b && e["other_id"] == a)
}

#[tokio::test]
async fn scoped_normalized_duplicates_track_updates_archive_and_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let s = Service::open(temp.path().join("anki.db")).await.unwrap();
    let project = run(&s, "projects.create", json!({"name":"p"})).await;
    let a = remember(&s, "one", "  Étape\n  Build    the crate ", None, None).await;
    let b = remember(&s, "two", "ÉTAPE build the CRATE", None, None).await;
    remember(
        &s,
        "one",
        "étape build the crate",
        None,
        project["id"].as_str(),
    )
    .await;
    let duplicate = candidates(&s, "duplicate").await;
    assert_eq!(duplicate.len(), 1);
    assert!(contains(&duplicate, &a, &b));
    assert!(candidates(&s, "similar").await.is_empty());
    assert_eq!(
        s.execute("owner", "maintenance.review", json!({"reason":"unknown"}))
            .await
            .unwrap_err()
            .status,
        400
    );
    sqlx::query("CREATE TRIGGER reject_review_test BEFORE INSERT ON activity BEGIN SELECT RAISE(ABORT,'rollback'); END")
        .execute(s.pool()).await.unwrap();
    let edit = json!({"id":b,"content":"unrelated replacement","expected_revision":1});
    assert!(
        s.execute("owner", "memories.update", edit.clone())
            .await
            .is_err()
    );
    sqlx::query("DROP TRIGGER reject_review_test")
        .execute(s.pool())
        .await
        .unwrap();
    assert_eq!(candidates(&s, "duplicate").await, duplicate);
    run(&s, "memories.update", edit).await;
    assert!(candidates(&s, "duplicate").await.is_empty());
    run(
        &s,
        "memories.restore",
        json!({"id":b,"expected_revision":2,"revision":1}),
    )
    .await;
    assert_eq!(candidates(&s, "duplicate").await, duplicate);
    run(
        &s,
        "memories.archive",
        json!({"id":b,"expected_revision":3}),
    )
    .await;
    assert!(candidates(&s, "duplicate").await.is_empty());
}

#[tokio::test]
async fn lexical_review_requires_evidence_and_strong_overlap() {
    let temp = tempfile::tempdir().unwrap();
    let s = Service::open(temp.path().join("anki.db")).await.unwrap();
    let text = "Please run the entire Rust test suite before deploying releases";
    let edited = "Please run the entire Rust test suite before deploying builds";
    let a = remember(&s, "Release: Notes", text, Some("src/lib.rs"), None).await;
    let b = remember(&s, "release notes", edited, Some("src/lib.rs"), None).await;
    let c = remember(
        &s,
        "alternative",
        "Please run the entire Rust test suite before deploying changes",
        Some("src/lib.rs"),
        None,
    )
    .await;
    remember(
        &s,
        "release notes",
        "A complete guide to gardening",
        Some("src/lib.rs"),
        None,
    )
    .await;
    remember(
        &s,
        "unrelated",
        "Please run the entire Rust test suite before deploying artifacts",
        None,
        None,
    )
    .await;
    let project = run(&s, "projects.create", json!({"name":"private"})).await;
    remember(
        &s,
        "release notes",
        text,
        Some("src/lib.rs"),
        project["id"].as_str(),
    )
    .await;
    let found = candidates(&s, "similar").await;
    assert_eq!(found.len(), 3);
    assert!(contains(&found, &a, &b) && contains(&found, &a, &c) && contains(&found, &b, &c));
    assert!(
        found
            .iter()
            .all(|c| c["id"] != c["other_id"] && c["reason"] == "similar")
    );
    assert!(candidates(&s, "duplicate").await.is_empty());
    assert_eq!(found, candidates(&s, "similar").await);
    let limited = run(
        &s,
        "maintenance.review",
        json!({"reason":"similar","limit":"1"}),
    )
    .await;
    assert_eq!(limited["candidates"], json!([found[0]]));
    for reason in ["stale", "orphan", "contradiction"] {
        assert!(
            candidates(&s, reason)
                .await
                .iter()
                .all(|candidate| candidate["reason"] == reason)
        );
    }
}

#[tokio::test]
async fn upgrade_v1_backfills_multiple_batches_without_new_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("old.db");
    let pool = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    Migrator::with_migrations(vec![Migration::new(
        1,
        "core".into(),
        MigrationType::Simple,
        include_str!("../../../migrations/0001_core.sql").into_sql_str(),
        false,
    )])
    .run(&pool)
    .await
    .unwrap();
    sqlx::query(r#"WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<35)
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",importance,status,revision,created_at,created_by,updated_at,updated_by)
        SELECT 'old_'||n,'note '||n,'',CASE WHEN n=35 THEN 'SAME    TEXT' ELSE 'same text' END,
         'note',NULL,'[]','[]','normal','active',1,'2024-01-01','owner','2024-01-01','owner' FROM seq"#)
        .execute(&pool).await.unwrap();
    // Only the unpinned shared preference qualifies for background review.
    sqlx::query("UPDATE memories SET kind='preference',importance=CASE WHEN id='old_1' THEN 'pinned' ELSE 'normal' END WHERE id IN ('old_1','old_35')")
        .execute(&pool).await.unwrap();
    sqlx::query(r#"INSERT INTO memory_revisions SELECT id,revision,json_object(
        'id',id,'title',title,'summary',summary,'content',content,'kind',kind,'project_id',project_id,
        'tags',json(tags),'references',json("references"),'importance',importance,'status',status,'revision',revision,
        'created_at',created_at,'created_by',created_by,'updated_at',updated_at,'updated_by',updated_by) FROM memories"#)
        .execute(&pool).await.unwrap();
    pool.close().await;
    for pass in 0..2 {
        let s = Service::open(path.clone()).await.unwrap();
        let pending = s.maintenance_control("status").await.unwrap();
        assert_eq!(pending["pending"], 1 - pass);
        if pass == 0 {
            let review = s.maintenance_next(110_000).await.unwrap().unwrap();
            assert_eq!(review["anchor"], "old_35");
            assert_eq!(review["memories"].as_array().unwrap().len(), 1);
            s.maintenance_finish(
                review["review_id"].as_str().unwrap(),
                json!({
                    "actions":[{"action":"skip","reason":"No change"}]
                }),
            )
            .await
            .unwrap();
        }
        let stats:(i64,i64,i64,i64,i64)=sqlx::query_as("SELECT max(version),
            (SELECT count(*) FROM memories WHERE length(content_fingerprint)=32 AND review_terms IS NOT NULL),
            (SELECT count(DISTINCT content_fingerprint) FROM memories),
            (SELECT count(*) FROM activity),(SELECT count(*) FROM memory_revisions) FROM _sqlx_migrations")
            .fetch_one(s.pool()).await.unwrap();
        assert_eq!(stats, (anki_application::CORE_VERSION, 35, 1, 0, 35));
        assert_eq!(candidates(&s, "duplicate").await.len(), 34);
        // Simulate an interrupted upgrade's unprocessed rows on the next open.
        sqlx::query("UPDATE memories SET content_fingerprint=NULL WHERE id='old_35'")
            .execute(s.pool())
            .await
            .unwrap();
        s.pool().close().await;
    }
}

#[tokio::test]
async fn common_title_compares_at_most_three_predecessors_per_memory() {
    let temp = tempfile::tempdir().unwrap();
    let s = Service::open(temp.path().join("anki.db")).await.unwrap();
    for i in 0..10 {
        let title = if i % 2 == 0 {
            "Testing: Setup"
        } else {
            "TESTING   SETUP"
        };
        remember(
            &s,
            title,
            &format!("Run the local tests before releasing build {i}"),
            None,
            None,
        )
        .await;
    }
    let rows = candidates(&s, "similar").await;
    assert_eq!(rows.len(), 1 + 2 + 7 * 3);
    let mut counts = std::collections::BTreeMap::new();
    for row in &rows {
        let (id, other) = (
            row["id"].as_str().unwrap(),
            row["other_id"].as_str().unwrap(),
        );
        assert!(id > other);
        *counts.entry(id).or_insert(0) += 1;
    }
    assert!(counts.values().all(|count| *count <= 3));
}

#[tokio::test]
async fn pagination_counts_results_across_reasons_and_ends_on_exact_page() {
    let temp = tempfile::tempdir().unwrap();
    let s = Service::open(temp.path().join("anki.db")).await.unwrap();
    for i in 0..100 {
        remember(&s, &format!("note {i}"), &format!("body {i}"), None, None).await;
    }
    let exact = run(&s, "maintenance.review", json!({})).await;
    assert_eq!(exact["candidates"].as_array().unwrap().len(), 100);
    assert!(exact.get("next_offset").is_none());
    remember(&s, "duplicate", "BODY 1", None, None).await;
    let first = run(&s, "maintenance.review", json!({})).await;
    assert_eq!(first["next_offset"], 100);
    assert_eq!(first["candidates"][0]["reason"], "duplicate");
    assert_eq!(first["candidates"][1]["reason"], "orphan");
    let tail = run(&s, "maintenance.review", json!({"offset":"100"})).await;
    assert_eq!(tail["candidates"].as_array().unwrap().len(), 2);
    assert!(tail.get("next_offset").is_none());
    let all = run(&s, "maintenance.review", json!({"limit":500})).await;
    let mut joined = first["candidates"].as_array().unwrap().clone();
    joined.extend(tail["candidates"].as_array().unwrap().clone());
    assert_eq!(all["candidates"], json!(joined));
    let filtered = run(
        &s,
        "maintenance.review",
        json!({"offset":99,"reason":"orphan","limit":"1"}),
    )
    .await;
    assert_eq!(filtered["next_offset"], 100);
    assert_eq!(filtered["candidates"][0], tail["candidates"][0]);
    for offset in [102, i64::MAX] {
        assert_eq!(
            run(&s, "maintenance.review", json!({"offset":offset})).await,
            json!({"candidates":[]})
        );
    }
    for offset in [json!(-1), json!("invalid"), json!(1.5)] {
        assert_eq!(
            s.execute("owner", "maintenance.review", json!({"offset":offset}))
                .await
                .unwrap_err()
                .status,
            400
        );
    }
}

#[tokio::test]
async fn pages_continue_through_matches_and_other_reasons() {
    let temp = tempfile::tempdir().unwrap();
    let s = Service::open(temp.path().join("anki.db")).await.unwrap();
    let a = remember(&s, "topic", "run tests after every build", None, None).await;
    let b = remember(&s, "topic", "run tests after each build", None, None).await;
    remember(&s, "copy", "RUN TESTS after every build", None, None).await;
    run(
        &s,
        "relations.create",
        json!({"source":a,"target":b,"relation":"contradicts"}),
    )
    .await;
    sqlx::query("UPDATE memories SET updated_at='2001-01-01' WHERE id=?")
        .bind(&b)
        .execute(s.pool())
        .await
        .unwrap();
    let all = run(&s, "maintenance.review", json!({})).await;
    let reasons: Vec<_> = all["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        ["duplicate", "similar", "contradiction", "stale", "orphan"]
    );
    for i in 0..5 {
        let page = run(&s, "maintenance.review", json!({"limit":1,"offset":i})).await;
        assert_eq!(page["candidates"][0], all["candidates"][i]);
        if i == 4 {
            assert!(page.get("next_offset").is_none());
        } else {
            assert_eq!(page["next_offset"], i + 1);
        }
    }
}
