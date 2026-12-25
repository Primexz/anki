use super::*;

pub(super) struct Job {
    pub anchor: String,
    pub project: Option<String>,
    pub hints: Vec<String>,
    pub generation: i64,
    pub input_cap: Option<usize>,
    revision: i64,
    graph: i64,
}

// Normally one FIFO index seek suffices. If its project is already under
// review, seek the head of each idle scope instead of walking every ticket
// in a busy project. Shared preferences form a single NULL scope.
async fn head(db: &mut Db, lane: i64) -> Result<Option<String>> {
    let first: Option<(String, bool)> = sqlx::query_as(
        "SELECT j.memory_id,
            EXISTS(SELECT 1 FROM background_reviews r WHERE r.project_id IS j.project_id
                   AND r.receipt IS NULL AND r.expires_at>unixepoch())
            OR EXISTS(SELECT 1 FROM maintenance_locks WHERE memory_id=j.memory_id AND until_at>unixepoch())
         FROM background_jobs j WHERE fresh=? AND due_at<=unixepoch()
         ORDER BY due_at,memory_id LIMIT 1",
    )
    .bind(lane).fetch_optional(&mut *db).await?;
    match first {
        None => Ok(None),
        Some((id,false)) => Ok(Some(id)),
        Some((_,true)) => Ok(sqlx::query_scalar(
            "WITH scopes(id) AS (SELECT id FROM projects UNION ALL SELECT NULL),
             idle AS MATERIALIZED (
                SELECT id FROM scopes s WHERE NOT EXISTS(
                    SELECT 1 FROM background_reviews r WHERE r.project_id IS s.id
                    AND r.receipt IS NULL AND r.expires_at>unixepoch())
             )
             SELECT j.memory_id FROM idle i CROSS JOIN background_jobs j ON j.memory_id=(
                SELECT q.memory_id FROM background_jobs q INDEXED BY background_scope_ready
                WHERE q.project_id IS i.id AND q.fresh=? AND q.due_at<=unixepoch()
                  AND NOT EXISTS(SELECT 1 FROM maintenance_locks WHERE memory_id=q.memory_id AND until_at>unixepoch())
                ORDER BY q.due_at,q.memory_id LIMIT 1)
             ORDER BY j.due_at,j.memory_id LIMIT 1",
        ).bind(lane).fetch_optional(db).await?),
    }
}

// Two focus slots, one ordinary write and one backlog slot. Persist the
// rotation across restarts. An empty lane lends its slot to the others.
pub(super) async fn next(pool: &SqlitePool, config_id: &str) -> Result<Option<Job>> {
    let mut tx = pool.begin().await?;
    let state: Option<(i64, i64)> =
        sqlx::query_as("SELECT turn,generation FROM background_state WHERE NOT paused")
            .fetch_optional(&mut *tx)
            .await?;
    let Some((turn, generation)) = state else {
        return Ok(None);
    };
    let lanes = match turn {
        1 => [1, 2, 0],
        3 => [0, 2, 1],
        _ => [2, 1, 0],
    };
    type Row = (
        String,
        Option<String>,
        i64,
        i64,
        Option<String>,
        Option<i64>,
    );
    for lane in lanes {
        let Some(id) = head(&mut tx, lane).await? else {
            continue;
        };
        let row: Option<Row> = sqlx::query_as(
            "SELECT j.memory_id,j.project_id,m.revision,m.graph_version,j.hint_group,
                    (SELECT input_cap FROM maintenance_input_limits
                     WHERE memory_id=j.memory_id AND config_id=?2 AND ?2!='')
             FROM background_jobs j CROSS JOIN background_eligible m ON m.id=j.memory_id
             WHERE j.memory_id=?1",
        )
        .bind(id)
        .bind(config_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((anchor, project, revision, graph, group, cap)) = row else {
            continue;
        };
        let hints = sqlx::query_scalar(
            "SELECT memory_id FROM background_jobs WHERE hint_group=? AND project_id IS ?
             AND memory_id!=? AND due_at<=unixepoch() ORDER BY memory_id",
        )
        .bind(&group)
        .bind(&project)
        .bind(&anchor)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(Some(Job {
            anchor,
            project,
            hints,
            generation,
            input_cap: cap.and_then(|v| usize::try_from(v).ok()),
            revision,
            graph,
        }));
    }
    Ok(None)
}

// Even an oversized anchor spends its slot. A stream of skipped inputs
// must not keep the historical lane from getting a turn.
pub(super) async fn advance(db: &mut Db) -> Result<()> {
    sqlx::query("UPDATE background_state SET turn=(turn+1)%4")
        .execute(db)
        .await?;
    Ok(())
}

impl Job {
    pub(super) async fn ready(&self, db: &mut Db) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM background_jobs j
             JOIN background_eligible m ON m.id=j.memory_id CROSS JOIN background_state
             WHERE NOT paused AND m.id=? AND m.project_id IS ? AND m.revision=? AND m.graph_version=?
               AND j.generation<=? AND j.due_at<=unixepoch()
               AND NOT EXISTS(SELECT 1 FROM background_reviews r WHERE r.project_id IS m.project_id
                   AND r.receipt IS NULL AND r.expires_at>unixepoch())
               AND NOT EXISTS(SELECT 1 FROM maintenance_locks WHERE memory_id=m.id AND until_at>unixepoch()))",
        )
        .bind(&self.anchor).bind(&self.project).bind(self.revision).bind(self.graph).bind(self.generation)
        .fetch_one(db).await?)
    }

    pub(super) async fn postpone(&self, db: &mut Db) -> Result<()> {
        sqlx::query("UPDATE background_jobs SET due_at=unixepoch()+? WHERE memory_id=?")
            .bind(DAY)
            .bind(&self.anchor)
            .execute(db)
            .await?;
        Ok(())
    }
}

// Repair missing or drifted projections on the same bounded daily page as
// local consistency. Review an isolated note once when it ages into orphan
// status. The weekly pass follows changed adjacent notes in either direction,
// never unrelated activity elsewhere in the project.
pub(in crate::automation) async fn discover(
    db: &mut Db,
    ids: &[String],
    weekly: bool,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO background_jobs(memory_id,project_id,pending_at,due_at)
         SELECT m.id,m.project_id,unixepoch(),unixepoch()
         FROM json_each(?1) i CROSS JOIN background_eligible m ON m.id=i.value
         LEFT JOIN background_jobs j ON j.memory_id=m.id
         WHERE j.due_at IS NULL AND (
           j.reviewed_revision IS NOT m.revision OR j.reviewed_graph IS NOT m.graph_version OR (
             j.reviewed_at<=unixepoch()-?2 AND (
               (unixepoch(m.updated_at)+30*?2 BETWEEN j.reviewed_at+1 AND unixepoch()
                AND NOT EXISTS(SELECT 1 FROM memory_references WHERE memory_id=m.id)
                AND NOT EXISTS(SELECT 1 FROM relations WHERE source=m.id)
                AND NOT EXISTS(SELECT 1 FROM relations WHERE target=m.id))
               OR (?3 AND EXISTS(
                 SELECT 1 FROM relations r CROSS JOIN background_jobs n ON n.memory_id=r.target
                  WHERE r.source=m.id AND n.project_id IS m.project_id AND n.changed_at>j.reviewed_at
                 UNION ALL
                 SELECT 1 FROM relations r CROSS JOIN background_jobs n ON n.memory_id=r.source
                  WHERE r.target=m.id AND n.project_id IS m.project_id AND n.changed_at>j.reviewed_at
               ))
             )
           ))
         ON CONFLICT(memory_id) DO UPDATE SET pending_at=excluded.pending_at,due_at=excluded.due_at",
    )
    .bind(Json(ids)).bind(DAY).bind(weekly).execute(db).await?;
    Ok(())
}

impl Service {
    pub async fn maintenance_control(&self, action: &str) -> Result<Value> {
        if action == "status" {
            return status(&mut *self.pool.acquire().await?).await;
        }
        let (_permit, mut tx) = self.begin_write().await?;
        match action {
            "pause" | "resume" => {
                sqlx::query("UPDATE background_state SET paused=?")
                    .bind(action == "pause")
                    .execute(&mut *tx)
                    .await?;
                if action == "pause" {
                    // Invalidate in-flight proposals, including on restore.
                    sqlx::query(
                        "DELETE FROM maintenance_locks WHERE review_id IN
                        (SELECT review_id FROM background_reviews WHERE receipt IS NULL)",
                    )
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query("DELETE FROM background_reviews WHERE receipt IS NULL")
                        .execute(&mut *tx)
                        .await?;
                }
            }
            "run" => {
                sqlx::query(
                    "UPDATE background_jobs SET due_at=unixepoch() WHERE due_at>unixepoch()",
                )
                .execute(&mut *tx)
                .await?;
            }
            "reorganize" => {
                sqlx::query(
                    "INSERT INTO background_jobs(memory_id,project_id,pending_at,due_at)
                     SELECT id,project_id,unixepoch(),unixepoch() FROM background_eligible WHERE true
                     ON CONFLICT(memory_id) DO UPDATE SET
                       pending_at=coalesce(pending_at,excluded.pending_at),due_at=excluded.due_at",
                )
                .execute(&mut *tx).await?;
            }
            _ => return Err(invalid("Unknown maintenance action")),
        }
        let value = status(&mut tx).await?;
        tx.commit().await?;
        Ok(value)
    }
}

async fn status(db: &mut Db) -> Result<Value> {
    let Json(value) = sqlx::query_scalar(
        "SELECT json_object(
            'paused',json(CASE WHEN paused THEN 'true' ELSE 'false' END),
            'pending',pending,
            'oldest_pending_at',strftime('%Y-%m-%dT%H:%M:%SZ',oldest,'unixepoch'),
            'next_run_at',strftime('%Y-%m-%dT%H:%M:%SZ',CASE WHEN NOT paused THEN ready END,'unixepoch'),
            'last_success_at',strftime('%Y-%m-%dT%H:%M:%SZ',last_success,'unixepoch'),
            'links_created',links_created,'updated',updated,'merged',merged,'archived',archived)
         FROM background_state CROSS JOIN (
             SELECT count(*) pending,min(pending_at) oldest,min(max(due_at,coalesce(until_at,0))) ready
             FROM background_jobs LEFT JOIN maintenance_locks USING(memory_id) WHERE due_at IS NOT NULL
         )",
    )
    .fetch_one(db).await?;
    Ok(value)
}
