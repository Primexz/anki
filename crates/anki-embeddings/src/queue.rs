use super::*;
pub(crate) struct Job {
    section: i64,
    revision: i64,
    pub generation: i64,
    attempt: i64,
    pub text: String,
}

// Lease on disk so a crash only postpones the job. The attempt counter fences
// a late result even when a second process reclaimed exactly the same revision.
pub(crate) async fn claim(pool: &SqlitePool) -> Result<Option<Job>> {
    let job: Option<(i64, i64, i64, i64)> = sqlx::query_as(
        "UPDATE embedding_jobs SET ready_at=unixepoch()+60,attempts=attempts+1
         WHERE section_id=(SELECT j.section_id FROM embedding_jobs j JOIN embedding_config c
            ON c.model=j.model AND c.generation=j.generation AND c.enabled=1
            WHERE j.model=? AND j.ready_at<=unixepoch() ORDER BY j.ready_at,j.section_id LIMIT 1)
         RETURNING section_id,revision,generation,attempts",
    )
    .bind(MODEL)
    .fetch_optional(pool)
    .await?;
    let Some((section, revision, generation, attempt)) = job else {
        return Ok(None);
    };
    let text: Option<String> = sqlx::query_scalar(
        "SELECT substr(m.title||char(10)||CASE WHEN s.ordinal=0
        THEN s.summary||' '||s.tags||' '||s.sources ELSE s.body END,1,4096)
        FROM search_sections s JOIN memories m ON s.memory_id=m.id AND s.revision=m.revision
        WHERE s.section_id=? AND s.revision=? AND m.status='active'",
    )
    .bind(section)
    .bind(revision)
    .fetch_optional(pool)
    .await?;
    Ok(text.map(|text| Job {
        section,
        revision,
        generation,
        attempt,
        text,
    }))
}

pub(crate) async fn finish(pool: &SqlitePool, job: &Job, values: &[f32]) -> Result<bool> {
    let bytes = values
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect::<Vec<_>>();
    ensure!(cosine(values, &bytes).is_some(), "invalid embedding");
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO embedding_vectors(section_id,revision,model,generation,vector)
        SELECT j.section_id,j.revision,j.model,j.generation,? FROM embedding_jobs j
        JOIN embedding_config c ON c.enabled=1 AND c.model=j.model AND c.generation=j.generation
        JOIN search_sections s ON s.section_id=j.section_id AND s.revision=j.revision
        JOIN memories m ON m.id=s.memory_id AND m.status='active' AND m.revision=s.revision
        WHERE j.section_id=? AND j.revision=? AND j.model=? AND j.generation=? AND j.attempts=?",
    )
    .bind(bytes)
    .bind(job.section)
    .bind(job.revision)
    .bind(MODEL)
    .bind(job.generation)
    .bind(job.attempt)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 1 {
        sqlx::query("DELETE FROM embedding_jobs WHERE section_id=?")
            .bind(job.section)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn database(file: &Path) -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(file)
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap()
    }
    #[tokio::test]
    async fn durable_leases_and_generation_fences() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("db");
        let db = database(&file).await;
        sqlx::raw_sql("CREATE TABLE memories(id TEXT PRIMARY KEY,title TEXT,status TEXT,revision INTEGER);
            INSERT INTO memories VALUES('m','title','active',1);
            CREATE TABLE search_sections(section_id INTEGER PRIMARY KEY,memory_id TEXT,revision INTEGER,
                ordinal INTEGER,summary TEXT,tags TEXT,sources TEXT,body TEXT);
            INSERT INTO search_sections VALUES(1,'m',1,1,'','','','content');").execute(&db).await.unwrap();
        init(&mut db.acquire().await.unwrap()).await.unwrap();
        let status = embeddings(&db, dir.path(), "status").await.unwrap();
        assert_eq!(status["enabled"], false);
        assert_eq!(status["installed"], false);
        assert!(embeddings(&db, dir.path(), "enable").await.is_err());
        reset(&mut db.acquire().await.unwrap(), true).await.unwrap();
        let first = claim(&db).await.unwrap().unwrap();
        assert!(first.text.contains("content"));
        db.close().await;
        let db = database(&file).await;
        assert!(claim(&db).await.unwrap().is_none());
        sqlx::query("UPDATE embedding_jobs SET ready_at=0")
            .execute(&db)
            .await
            .unwrap();
        let second = claim(&db).await.unwrap().unwrap();
        let unit = vec![1.; DIM];
        assert!(!finish(&db, &first, &unit).await.unwrap());
        reset(&mut db.acquire().await.unwrap(), true).await.unwrap();
        let third = claim(&db).await.unwrap().unwrap();
        assert!(!finish(&db, &second, &unit).await.unwrap());
        sqlx::query("UPDATE memories SET revision=2")
            .execute(&db)
            .await
            .unwrap();
        assert!(!finish(&db, &third, &unit).await.unwrap());
        sqlx::query("UPDATE memories SET revision=1")
            .execute(&db)
            .await
            .unwrap();
        assert!(finish(&db, &third, &[0.; DIM]).await.is_err());
        assert!(finish(&db, &third, &unit).await.unwrap());
        assert!(!finish(&db, &third, &unit).await.unwrap());
        let status = embeddings(&db, dir.path(), "status").await.unwrap();
        assert_eq!(status["vectors"], 1);
        assert_eq!(status["pending"], 0);
        let status = embeddings(&db, dir.path(), "disable").await.unwrap();
        assert_eq!(status["vectors"], 0);
        assert_eq!(status["enabled"], false);
    }

    #[test]
    fn cosine_rejects_malformed_and_non_finite() {
        let vector = vec![1.; DIM];
        let bytes = (-2f32).to_le_bytes().repeat(DIM);
        assert_eq!(cosine(&vector, &bytes), Some(-1.));
        assert_eq!(cosine(&vector, &[0; DIM * 4]), None);
        assert_eq!(cosine(&vector, &bytes[..200]), None);
        assert_eq!(cosine(&vector, &f32::NAN.to_le_bytes().repeat(DIM)), None);
    }
}
