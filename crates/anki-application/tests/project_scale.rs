//! cargo test -p anki-application --test project_scale -- --ignored --nocapture
//! Timings are diagnostic. Assert the plan and results, never a wall-clock limit.
use anki_application::Service;
use serde_json::json;
use sqlx::Row;
use std::time::Instant;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn merge_plan(s: &Service) -> Result<Vec<String>> {
    Ok(
        sqlx::query("EXPLAIN QUERY PLAN DELETE FROM memories WHERE project_id='p'")
            .fetch_all(s.pool())
            .await?
            .iter()
            .map(|r| r.get::<String, _>("detail"))
            .filter(|line| line.contains("merges"))
            .collect(),
    )
}

#[tokio::test]
async fn project_delete_seeks_both_merge_foreign_keys() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let s = Service::open(dir.path().join("plan.db")).await?;
    let plan = merge_plan(&s).await?;
    for index in ["merges_source", "merges_target"] {
        assert!(plan.iter().any(|line| line.contains(index)), "{plan:?}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "synthetic 21,000-memory comparison"]
async fn project_deletion_with_unrelated_merges() -> Result<()> {
    for indexed in [false, true] {
        let dir = tempfile::tempdir()?;
        let s = Service::open(dir.path().join("scale.db")).await?;
        if !indexed {
            sqlx::raw_sql("DROP INDEX merges_source; DROP INDEX merges_target;")
                .execute(s.pool())
                .await?;
        }
        let mut tx = s.pool().begin().await?;
        sqlx::raw_sql(r#"
            INSERT INTO projects VALUES('p','Selected','','owner'),('q','Survivors','','owner');
            WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<20999)
            INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
                importance,status,revision,created_at,created_by,updated_at,updated_by)
            SELECT printf('m%05d',i),'Title','','Body','note',iif(i<1000,'p','q'),'[]','[]','normal',
                CASE WHEN i<1000 AND i%4=2 THEN 'archived' WHEN i%2=0 THEN 'superseded'
                     ELSE 'active' END,2,'','owner','','owner' FROM n;
            INSERT INTO memory_revisions SELECT id,revision,json_object('id',id,'content',content) FROM memories;
            INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
                SELECT id,revision,0,title,'','','',content FROM memories WHERE status='active';
            INSERT INTO merges SELECT s.id,s.id,t.id,2,2,0,0,'[]',0
                FROM memories s JOIN memories t ON t.rowid=s.rowid+1 WHERE s.status='superseded';
            INSERT INTO redirects SELECT source,target,id FROM merges;
            INSERT INTO relations SELECT s.id,t.id,'references' FROM memories s
                JOIN memories t ON t.rowid=s.rowid+1000 WHERE s.project_id='p' AND s.status='active';
            INSERT INTO relations SELECT s.id,t.id,'related_to' FROM memories s
                JOIN memories t ON t.rowid=s.rowid+2 WHERE s.project_id='p' AND s.status='active';
        "#).execute(&mut *tx).await?;
        tx.commit().await?;
        let plan = merge_plan(&s).await?;
        let start = Instant::now();
        let preview = s
            .execute("owner", "projects.deletion_preview", json!({"id":"p"}))
            .await?;
        let elapsed = start.elapsed();
        assert_eq!(
            preview["counts"],
            json!({"active":500,"archived":250,"superseded":250,"total":1000})
        );
        let start = Instant::now();
        let result = s
            .execute(
                "owner",
                "projects.delete",
                json!({
                    "id":"p","confirm_name":"Selected","preview_token":preview["preview_token"]
                }),
            )
            .await?;
        eprintln!(
            "indexed={indexed} preview={elapsed:?} delete={:?} plan={plan:?}",
            start.elapsed()
        );
        assert_eq!(result["counts"], preview["counts"]);
        let remaining: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM memories),(SELECT count(*) FROM merges),
             (SELECT count(*) FROM redirects),(SELECT count(*) FROM relations)",
        )
        .fetch_one(s.pool())
        .await?;
        assert_eq!(remaining, (20_000, 10_000, 10_000, 0));
        s.pool().close().await;
    }
    Ok(())
}
