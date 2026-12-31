//! Project management never follows a redirect or expands scope to shared memories.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rename {
    id: String,
    name: String,
    expected_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delete {
    id: String,
    confirm_name: String,
    preview_token: String,
}

#[derive(Default, Serialize)]
struct Counts {
    active: u64,
    archived: u64,
    superseded: u64,
    total: u64,
}

#[derive(Serialize)]
pub(super) struct Preview {
    id: String,
    name: String,
    counts: Counts,
    preview_token: String,
}

#[derive(Serialize)]
pub(super) struct Deleted {
    id: String,
    deleted: bool,
    counts: Counts,
}

async fn current_name(db: &mut Db, id: &str) -> Result<String> {
    if !valid_id(id) {
        return Err(invalid("Invalid project ID"));
    }
    Ok(sqlx::query_scalar("SELECT name FROM projects WHERE id=?")
        .bind(id)
        .fetch_one(db)
        .await?)
}

pub(super) async fn rename(db: &mut Db, actor: &str, request: Rename) -> Result<(String, String)> {
    let Rename {
        id,
        name,
        expected_name,
    } = request;
    let name = anki_domain::label(&name, 128)?;
    // Compare exactly, even though the unique name constraint uses NOCASE.
    let current = current_name(db, &id).await?;
    if current != expected_name {
        return Err(conflict("Project name changed. Reload and retry."));
    }
    if current != name {
        sqlx::query("UPDATE projects SET name=? WHERE id=?")
            .bind(&name)
            .bind(&id)
            .execute(&mut *db)
            .await?;
        audit(db, actor, "projects.rename", &id, None, json!({})).await?;
    }
    Ok((id, name))
}

pub(super) async fn preview(db: &mut Db, id: String) -> Result<Preview> {
    let name = current_name(db, &id).await?;
    let mut counts = Counts::default();
    let mut hash = Sha256::new();
    hash.update(
        serde_json::to_vec(&("anki.projects.delete.v1", &id, &name)).map_err(|_| internal())?,
    );
    // Each JSON array frames one version tuple. Stream one ordered snapshot
    // without loading any bodies or retaining the whole project in memory.
    let mut rows = sqlx::query_as::<_, (String, String)>(
        "SELECT status,json_array(id,revision,graph_version,status)
         FROM memories WHERE project_id=? ORDER BY id",
    )
    .bind(&id)
    .fetch(db);
    while let Some(row) = std::future::poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
        let (status, tuple) = row?;
        match status.as_str() {
            "active" => counts.active += 1,
            "archived" => counts.archived += 1,
            "superseded" => counts.superseded += 1,
            _ => return Err(internal()),
        }
        counts.total += 1;
        hash.update(tuple);
    }
    drop(rows);
    Ok(Preview {
        id,
        name,
        counts,
        preview_token: hex::encode(hash.finalize()),
    })
}

// Drive all membership probes from the locks and pending assignments. A
// project can have many more memories than there are outstanding reviews.
const PENDING_REVIEWS: &str = "
    WITH leased AS MATERIALIZED (
        SELECT l.review_id FROM maintenance_locks l
        CROSS JOIN memories m ON m.id=l.memory_id
        WHERE l.review_id IS NOT NULL AND m.project_id=?1
    )
    SELECT review_id FROM background_reviews r WHERE receipt IS NULL AND
        (project_id=?1 OR review_id IN leased OR
         EXISTS(SELECT 1 FROM memories WHERE id=r.anchor AND project_id=?1) OR
         EXISTS(SELECT 1 FROM json_each(r.versions) v
                CROSS JOIN memories m ON m.id=v.value->>'id' WHERE m.project_id=?1))
    UNION
    SELECT review_id FROM maintenance_reviews r WHERE applied IS NULL AND
        (review_id IN leased OR EXISTS(
            SELECT 1 FROM json_tree(r.assignments) a
            CROSS JOIN memories m ON m.id=a.atom WHERE m.project_id=?1))";

async fn clear_reviews(db: &mut Db, id: &str) -> Result<()> {
    // Reviews can predate a scope change. Cancel the entire affected lease,
    // including locks on surviving participants, but keep completed receipts.
    let reviews: Vec<String> = sqlx::query_scalar(PENDING_REVIEWS)
        .bind(id)
        .fetch_all(&mut *db)
        .await?;
    if !reviews.is_empty() {
        for statement in [
            "DELETE FROM maintenance_locks WHERE review_id IN (SELECT value FROM json_each(?))",
            "DELETE FROM background_reviews WHERE receipt IS NULL AND review_id IN (SELECT value FROM json_each(?))",
            "DELETE FROM maintenance_reviews WHERE applied IS NULL AND review_id IN (SELECT value FROM json_each(?))",
        ] {
            sqlx::query(statement)
                .bind(Json(&reviews))
                .execute(&mut *db)
                .await?;
        }
    }
    Ok(())
}

async fn detach_merges(db: &mut Db, actor: &str, id: &str) -> Result<()> {
    // A merge target may have moved since the merge. A surviving source
    // must keep its redirect and cannot lose the history behind it.
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM memories t JOIN redirects r ON r.target=t.id
         JOIN memories s ON s.id=r.source WHERE t.project_id=?1 AND s.project_id IS NOT ?1)",
    )
    .bind(id)
    .fetch_one(&mut *db)
    .await?
    {
        return Err(conflict(
            "Cannot delete a project with incoming redirects from another scope",
        ));
    }
    let outgoing: Vec<String> = sqlx::query_scalar(
        "SELECT r.merge_id FROM memories s
         JOIN redirects r ON r.source=s.id JOIN memories t ON t.id=r.target
         WHERE s.project_id=?1 AND t.project_id IS NOT ?1",
    )
    .bind(id)
    .fetch_all(&mut *db)
    .await?;
    memory::finalize_merges(db, actor, &outgoing).await?;
    // Remove every internal redirect together before its RESTRICT target
    // can be deleted. Merge receipts cascade with either memory endpoint.
    sqlx::query(
        "DELETE FROM redirects WHERE source IN (SELECT id FROM memories WHERE project_id=?)",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn delete(db: &mut Db, actor: &str, request: Delete) -> Result<Deleted> {
    let Delete {
        id,
        confirm_name,
        preview_token,
    } = request;
    if preview_token.trim().is_empty() {
        return Err(invalid("A deletion preview token is required"));
    }
    // BEGIN IMMEDIATE covers the fresh snapshot, all cascades and the audit.
    let snapshot = preview(db, id).await?;
    if preview_token != snapshot.preview_token {
        return Err(AppError::new(
            409,
            "stale_preview",
            "Project changed. Request a fresh deletion preview.",
        ));
    }
    if confirm_name != snapshot.name {
        return Err(invalid("Confirm the exact project name"));
    }
    let Preview { id, counts, .. } = snapshot;
    detach_merges(db, actor, &id).await?;
    clear_reviews(db, &id).await?;
    // Foreign keys remove revisions, links, search sections (including FTS
    // and vectors) and maintenance jobs. Relation triggers update survivors.
    let removed = sqlx::query("DELETE FROM memories WHERE project_id=?")
        .bind(&id)
        .execute(&mut *db)
        .await?;
    if removed.rows_affected() != counts.total {
        return Err(internal());
    }
    sqlx::query("DELETE FROM projects WHERE id=?")
        .bind(&id)
        .execute(&mut *db)
        .await?;
    audit(
        db,
        actor,
        "projects.delete",
        &id,
        None,
        json!({"counts":counts}),
    )
    .await?;
    Ok(Deleted {
        id,
        deleted: true,
        counts,
    })
}

#[cfg(test)]
#[tokio::test]
async fn pending_review_checks_probe_participants_without_listing_the_project() -> Result<()> {
    use sqlx::Row;
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("plan.db")).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
    let plan = query
        .push(PENDING_REVIEWS)
        .build()
        .bind("p")
        .fetch_all(s.pool())
        .await?
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!plan.contains("memories_scope"), "{plan}");
    assert_eq!(
        plan.matches("sqlite_autoindex_memories_1 (id=?)").count(),
        4,
        "{plan}"
    );
    Ok(())
}
