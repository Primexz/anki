//! Check one projection in the scheduler's write transaction. Match retrieval
//! startup's ordinal-zero revision test without loading healthy memory text.
use super::*;

const HEAD: &str = "
    SELECT m.revision, EXISTS(
        SELECT 1 FROM search_sections AS s INDEXED BY search_head_revision
        WHERE s.ordinal=0 AND s.memory_id=m.id AND s.revision=m.revision
    )
    FROM memories AS m INDEXED BY search_active_revision
    WHERE m.status='active' AND m.id=?";

pub(super) async fn verify(db: &mut Db, id: &str) -> Result<()> {
    let active: Option<(i64, bool)> = sqlx::query_as(HEAD)
        .bind(id)
        .fetch_optional(&mut *db)
        .await?;
    match active {
        Some((_, true)) => Ok(()),
        Some((revision, false)) => {
            let snapshot = memory::load(db, id, Some(revision)).await?;
            if snapshot.id != id
                || snapshot.revision != revision
                || snapshot.status != Status::Active
            {
                return Err(internal());
            }
            anki_retrieval::index(db, &json!(snapshot))
                .await
                .map_err(|_| internal())
        }
        // Archived, superseded or purged since enqueue. A body can linger
        // even when there is no ordinal-zero row.
        None => anki_retrieval::remove(db, id).await.map_err(|_| internal()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    #[tokio::test]
    async fn head_check_seeks_both_startup_indexes() -> Result<()> {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await?;
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
        let plan = query
            .push(HEAD)
            .build()
            .bind("id")
            .fetch_all(service.pool())
            .await?
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join("\n");
        for seek in [
            "COVERING INDEX search_active_revision (id=?)",
            "COVERING INDEX search_head_revision (memory_id=? AND revision=?)",
        ] {
            assert!(plan.contains(seek), "{plan}");
        }
        Ok(())
    }

    async fn add(db: &mut Db) -> Result<String> {
        let record = memory::create(
            db,
            "owner",
            json!({
                "project_id":null, "title":"Build", "content":"Original body."
            }),
        )
        .await?;
        Ok(record["id"].as_str().unwrap().to_owned())
    }

    #[tokio::test]
    async fn daily_sweep_repairs_without_a_new_canonical_write() -> Result<()> {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await?;
        let mut tx = service.pool().begin_with("BEGIN IMMEDIATE").await?;
        let id = add(&mut tx).await?;
        tx.commit().await?;
        service.maintenance_tick().await?;
        // Lose the projection after processing the dirty queue. Force the
        // next daily pass while keeping the same server and revision.
        sqlx::query("DELETE FROM search_sections WHERE memory_id=?")
            .bind(&id)
            .execute(service.pool())
            .await?;
        service.maintenance_tick_with(15, 0, 7).await?;
        let restored: (i64, bool) = sqlx::query_as(HEAD)
            .bind(&id)
            .fetch_one(service.pool())
            .await?;
        assert_eq!(restored, (1, true));
        Ok(())
    }

    #[tokio::test]
    async fn rebuilds_missing_and_stale_heads_from_current_revision_only_once() -> Result<()> {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await?;
        let mut tx = service.pool().begin_with("BEGIN IMMEDIATE").await?;
        let id = add(&mut tx).await?;
        let other = add(&mut tx).await?;
        let current = memory::mutate(
            &mut tx,
            "owner",
            "memories.update",
            json!({
                "id":id, "expected_revision":1, "content":"Current body.", "tags":["rust"],
                "references":[{"path":"src/lib.rs","symbol":"run"}]
            }),
        )
        .await?;
        sqlx::query("DELETE FROM search_sections WHERE memory_id=? AND ordinal=0")
            .bind(&other)
            .execute(&mut *tx)
            .await?;
        for damage in [
            "DELETE FROM search_sections WHERE memory_id=? AND ordinal=0",
            "UPDATE search_sections SET revision=1 WHERE memory_id=? AND ordinal=0",
        ] {
            sqlx::query(damage).bind(&id).execute(&mut *tx).await?;
            verify(&mut tx, &id).await?;
            let rows: Vec<(i64, i64, String, String, String)> = sqlx::query_as(
                "SELECT revision,ordinal,tags,sources,body FROM search_sections
                 WHERE memory_id=? ORDER BY ordinal",
            )
            .bind(&id)
            .fetch_all(&mut *tx)
            .await?;
            assert_eq!(
                rows,
                vec![
                    (2, 0, "rust".into(), "src/lib.rs run".into(), "".into()),
                    (2, 1, "".into(), "".into(), "Current body.".into()),
                ]
            );
            assert_eq!(memory::get(&mut tx, &id).await?, current);
            let changes = sqlx::query_scalar::<_, i64>("SELECT total_changes()")
                .fetch_one(&mut *tx)
                .await?;
            verify(&mut tx, &id).await?;
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT total_changes()")
                    .fetch_one(&mut *tx)
                    .await?,
                changes
            );
        }
        assert_eq!(
            sqlx::query_as::<_, (i64, bool)>(HEAD)
                .bind(&other)
                .fetch_one(&mut *tx)
                .await?,
            (1, false)
        );
        Ok(())
    }

    #[tokio::test]
    async fn clears_inactive_sections_even_without_a_head() -> Result<()> {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await?;
        let mut tx = service.pool().begin_with("BEGIN IMMEDIATE").await?;
        let archived = add(&mut tx).await?;
        memory::mutate(
            &mut tx,
            "owner",
            "memories.archive",
            json!({
                "id":archived,"expected_revision":1
            }),
        )
        .await?;
        let superseded = add(&mut tx).await?;
        let replacement = add(&mut tx).await?;
        graph::change(
            &mut tx,
            "owner",
            "relations.create",
            decode(json!({
                "source":replacement,"target":superseded,"relation":"supersedes",
                "source_revision":1,"target_revision":1
            }))?,
        )
        .await?;
        for id in [&archived, &superseded] {
            let before = memory::get(&mut tx, id).await?;
            sqlx::query("INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
                VALUES(?,1,1,'','','','','Lingering body.')").bind(id).execute(&mut *tx).await?;
            verify(&mut tx, id).await?;
            verify(&mut tx, id).await?;
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM search_sections WHERE memory_id=?"
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?,
                0
            );
            assert_eq!(memory::get(&mut tx, id).await?, before);
        }
        verify(&mut tx, "absent").await?;
        Ok(())
    }
}
